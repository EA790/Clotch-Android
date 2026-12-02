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

pub struct ValorantTracker {
    pub(crate) combat: CombatHighlightTracker,
    pub(crate) current_agent: String,
    pub(crate) current_weapon: String,
    pub(crate) bodyshots: u32,
    pub(crate) legshots: u32,
    pub(crate) presence_loop_state: String,
    pub(crate) presence_updated_at: Option<Instant>,
    pub(crate) presence_match_active: bool,
    flow_re: Regex,
    map_re: Regex,
    agent_re: Regex,
    weapon_re: Regex,
    legshot_re: Regex,
    round_end_re: Regex,
    round_start_re: Regex,
    kill_re: Regex,
    death_re: Regex,
    assist_re: Regex,
    headshot_re: Regex,
    ace_re: Regex,
    clutch_re: Regex,
    plant_re: Regex,
    defuse_re: Regex,
}

impl Default for ValorantTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ValorantTracker {
    pub fn new() -> Self {
        Self {
            combat: CombatHighlightTracker::for_game("valorant"),
            current_agent: String::new(),
            current_weapon: String::new(),
            bodyshots: 0,
            legshots: 0,
            presence_loop_state: String::new(),
            presence_updated_at: None,
            presence_match_active: false,
            flow_re: compile_re(
                r"LogGameFlowStateManager:.*Transitioning from (?P<from>[A-Za-z0-9_]+) to (?P<to>[A-Za-z0-9_]+)",
            ),
            map_re: compile_re(r"LogMapLoadModel:.*Map Name:\s*(?P<map>[A-Za-z0-9_/-]+)"),
            agent_re: compile_re(
                r"(?i)(?:LocalPlayer.*?(?:Character|Agent|Pawn)|Pregame.*?(?:Local|Lock).*?(?:Character|Agent)|SpawnedLocalPawn.*?(?:Characters/|Character_|Default__)|LocalPawn.*?(?:Characters/|Character_|Default__))[^a-zA-Z0-9]*(?P<agent>Wushu|Jett|Vampire|Reyna|Wraith|Omen|Hunter|Sova|Clay|Raze|Pandemic|Viper|Thorne|Sage|Phoenix|Gumshoe|Cypher|Sarge|Brimstone|Breach|Killjoy|Guide|Skye|Stealth|Yoru|Rift|Astra|Grenadier|KAYO|Deadeye|Chamber|Sprinter|Neon|BountyHunter|Fade|Mage|Harbor|AggroBot|Gekko|Cable|Deadlock|Sequoia|Iso|Smonk|Clove|Cashew|Vyse|Terra|Tejo|Glass|Waylay|Veto)",
            ),
            weapon_re: compile_re(
                r"(?i)(?:Equippables/Guns/|Weapon_|Gun_|KillFeed.*)(?P<weapon>Vandal|Rifle_AK|Phantom|Rifle_Carbine|Operator|Sniper_Bolt|Sheriff|Luger|Ghost|CorePistol|Spectre|SMG_MP5|Guardian|DMR|Bulldog|Rifle_Burst|Marshal|LeverSniper|Outlaw|DoubleSniper|Judge|AutomaticShotgun|Bucky|PumpShotgun|Odin|HeavyMachineGun|Ares|LightMachineGun|Stinger|Vector|Frenzy|AutoPistol|Shorty|SawedOff|Classic|BasePistol|Melee|Knife)",
            ),
            legshot_re: compile_re(
                r"(?i)(?:HitZone|HitGroup|DamageZone|LimbShot|LegShot).*?(?:Leg|Thigh|Calf|Foot)",
            ),
            round_end_re: compile_re(
                r"(?i)(?:AShooterGameState::OnRoundEnded for round '(?P<round>[0-9]+)'|OnRoundEnded.*?round[^0-9]*(?P<round_alt>[0-9]+)|RoundEnded|TransitionToPostRound)",
            ),
            round_start_re: compile_re(
                r"(?i)(?:AShooterGameState::(?:OnRoundStarted|TransitionToRoundPhase|BeginRound)|OnRoundStarted|BeginBuyPhase|TransitionToBuyPhase)",
            ),
            kill_re: compile_re(
                r"(?i)(?:LogShooterCharacter|LogShooterGameState|LogVO|PlayBark|AudBasePawnVOComponent|KillBanner|CombatLog|Telemetry).*?(?:EnemyKilled|ConfirmKill|Bark_Kill|VO_Kill|MeKill|PlayKillBanner|KillConfirm|LocalPlayerKill|KillBannerData|KillMedal|Kill_Stinger)",
            ),
            death_re: compile_re(
                r"(?i)(?:LogShooterCharacter|CombatLog|Telemetry|ShooterGameState).*?(?:LocalPlayerDied|OnLocalPlayerDied|MeDied|KilledByEnemy)",
            ),
            assist_re: compile_re(
                r"(?i)(?:LogShooterCharacter|CombatLog|Telemetry|ShooterGameState).*?(?:LocalPlayerAssist|ConfirmAssist)",
            ),
            headshot_re: compile_re(
                r"(?i)(?:LogShooterCharacter|LogShooterGameState|LogVO|PlayBark|AudBasePawnVOComponent|KillBanner|CombatLog|Telemetry).*?(?:Headshot|Bark_Headshot|VO_Headshot|HeadShotKill)",
            ),
            ace_re: compile_re(
                r"(?i)(?:LogShooterCharacter|LogShooterGameState|LogVO|PlayBark|AudBasePawnVOComponent|KillBanner|Announcement).*?(?:Bark_Ace|VO_Ace|PlayAceBanner|AceBanner|Pentakill)",
            ),
            clutch_re: compile_re(
                r"(?i)(?:LogShooterCharacter|LogShooterGameState|LogVO|PlayBark|AudBasePawnVOComponent|KillBanner|Announcement).*?(?:Bark_Clutch|VO_Clutch|PlayClutchBanner|ClutchBanner|LastPlayerStandingWin|ClutchWin)",
            ),
            plant_re: compile_re(
                r"(?i)(?:LogShooterGameState|AShooterGameState|PlayBark|AudBasePawnVOComponent|Bomb).*?(?:BombPlanted|SpikePlanted|OnBombPlanted|Bark_Plant|PlantSpike)",
            ),
            defuse_re: compile_re(
                r"(?i)(?:LogShooterGameState|AShooterGameState|PlayBark|AudBasePawnVOComponent|Bomb).*?(?:BombDefused|SpikeDefused|OnBombDefused|Bark_Defuse|DefuseSpike)",
            ),
        }
    }

    fn is_gameplay_state(s: &str) -> bool {
        if s.starts_with("InGameTo") {
            return false;
        }
        s.starts_with("InGame")
            || s.contains("ShootingRange")
            || s.contains("CustomGame")
            || s.contains("Skirmish")
            || s.contains("Deathmatch")
            || s.contains("Swiftplay")
            || s.contains("SpikeRush")
            || s.contains("HURM")
    }

    pub fn normalize_valorant_map(raw: &str) -> Option<&'static str> {
        let last_seg = raw
            .trim()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(raw)
            .trim();
        let lower = last_seg.to_lowercase();
        if lower.is_empty()
            || lower.starts_with("init")
            || lower.contains("mainmenu")
            || lower.contains("characterselect")
            || lower.contains("transition")
            || lower.contains("uilevel")
            || lower.contains("frontend")
            || lower.contains("lobby")
            || lower == "none"
            || lower == "null"
            || lower == "entry"
            || lower == "startup"
        {
            return None;
        }
        let base = lower
            .trim_end_matches("_p")
            .trim_end_matches("_v2")
            .trim_end_matches("v2")
            .trim_end_matches("_art")
            .trim_end_matches("_lighting");
        if base == "ascent" || lower.contains("ascent") {
            Some("Ascent")
        } else if base == "triad" || base == "haven" || lower.contains("triad") || lower.contains("haven") {
            Some("Haven")
        } else if base == "duality" || base == "bind" || lower.contains("duality") || lower.contains("bind") {
            Some("Bind")
        } else if base == "bonsai" || base == "split" || lower.contains("bonsai") || lower.contains("split") {
            Some("Split")
        } else if base == "port" || base == "icebox" || lower.contains("icebox") {
            Some("Icebox")
        } else if base == "foxtrot" || base == "breeze" || lower.contains("foxtrot") || lower.contains("breeze") {
            Some("Breeze")
        } else if base == "canyon" || base == "fracture" || lower.contains("canyon") || lower.contains("fracture") {
            Some("Fracture")
        } else if base == "pitt" || base == "pearl" || lower.contains("pitt") || lower.contains("pearl") {
            Some("Pearl")
        } else if base == "jam" || base == "lotus" || lower.contains("lotus") {
            Some("Lotus")
        } else if base == "juliett" || base == "sunset" || lower.contains("juliett") || lower.contains("sunset") {
            Some("Sunset")
        } else if base == "infinity" || base == "abyss" || lower.contains("infinity") || lower.contains("abyss") {
            Some("Abyss")
        } else if base == "rook" || base == "corrode" || lower.contains("corrode") {
            Some("Corrode")
        } else if base == "poveglia" || base == "range" || base == "shootingrange" || lower.contains("poveglia") || lower.contains("shootingrange") {
            Some("The Range")
        } else if base == "hurm_alley" || base == "district" || lower.contains("hurm_alley") || lower.contains("district") {
            Some("District")
        } else if base == "hurm_bowl" || base == "kasbah" || lower.contains("hurm_bowl") || lower.contains("kasbah") {
            Some("Kasbah")
        } else if base == "hurm_yard" || base == "piazza" || lower.contains("hurm_yard") || lower.contains("piazza") {
            Some("Piazza")
        } else if base == "hurm_helix" || base == "drift" || lower.contains("hurm_helix") || lower.contains("drift") {
            Some("Drift")
        } else if base == "hurm_highground"
            || base == "hurm_higherground"
            || base == "hurm_higherdground"
            || base == "glitch"
            || lower.contains("hurm_high")
            || lower.contains("glitch")
        {
            Some("Glitch")
        } else if lower.starts_with("skirmish") {
            Some("Skirmish")
        } else {
            None
        }
    }

    pub fn normalize_valorant_agent(raw: &str) -> Option<&'static str> {
        let lower = raw.trim().to_lowercase();
        if lower.is_empty() {
            return None;
        }
        if lower.contains("wushu") || lower.contains("jett") || lower.contains("add6443a-41bd-e414-f6ad-e58d267f4e95") {
            Some("Jett")
        } else if lower.contains("vampire") || lower.contains("reyna") || lower.contains("a3bfb853-43b2-7238-a4f1-ad90e9e46bcc") {
            Some("Reyna")
        } else if lower.contains("wraith") || lower.contains("omen") || lower.contains("8e253930-4c05-31dd-1b6c-968525494517") {
            Some("Omen")
        } else if lower.contains("hunter") && !lower.contains("bounty") || lower.contains("sova") || lower.contains("320b2a48-4d9b-a075-30f1-1f93a9b638fa") {
            Some("Sova")
        } else if lower.contains("clay") || lower.contains("raze") || lower.contains("f94c3b30-42be-e959-889c-5aa313dba261") {
            Some("Raze")
        } else if lower.contains("pandemic") || lower.contains("viper") || lower.contains("707eab51-4836-f488-046a-cda6bf494859") {
            Some("Viper")
        } else if lower.contains("thorne") || lower.contains("sage") || lower.contains("569fdd95-4d10-43ab-ca70-79becc718b46") {
            Some("Sage")
        } else if lower.contains("phoenix") || lower.contains("eb93336a-449b-9c1b-0a54-a891f7921d69") {
            Some("Phoenix")
        } else if lower.contains("gumshoe") || lower.contains("cypher") || lower.contains("117ed9e3-49f3-6512-3ccf-0cada7e3823b") {
            Some("Cypher")
        } else if lower.contains("sarge") || lower.contains("brimstone") || lower.contains("9f0d8ba9-4140-b941-57d3-a7ad57c6b417") {
            Some("Brimstone")
        } else if lower.contains("breach") || lower.contains("5f8d3a7f-467b-97f3-062c-13acf203c006") {
            Some("Breach")
        } else if lower.contains("killjoy") || lower.contains("1e58de9c-4950-5125-93e9-a0aee9f98746") {
            Some("Killjoy")
        } else if lower.contains("guide") || lower.contains("skye") || lower.contains("6f2a04ca-43e0-be17-7f36-b3908627744d") {
            Some("Skye")
        } else if lower.contains("stealth") || lower.contains("yoru") || lower.contains("7f94d92c-4234-0a36-9646-3a87eb8b5c89") {
            Some("Yoru")
        } else if lower.contains("rift") || lower.contains("astra") || lower.contains("41fb69c1-4189-7b37-f117-bcaf1e96f1bf") {
            Some("Astra")
        } else if lower.contains("grenadier") || lower.contains("kayo") || lower.contains("kay/o") || lower.contains("601dbbe7-43ce-be57-2a40-4abd24953621") {
            Some("KAY/O")
        } else if lower.contains("deadeye") || lower.contains("chamber") || lower.contains("22697a3d-45bf-8dd7-4fec-84a9e28c69d7") {
            Some("Chamber")
        } else if lower.contains("sprinter") || lower.contains("neon") || lower.contains("bb2a4828-46eb-8cd1-e765-15848195d751") {
            Some("Neon")
        } else if lower.contains("bountyhunter") || lower.contains("fade") || lower.contains("dade69b4-4f5a-8528-247b-219e5a1facd6") {
            Some("Fade")
        } else if lower.contains("mage") || lower.contains("harbor") || lower.contains("95b78ed7-4637-86d9-7e41-71ba8c293152") {
            Some("Harbor")
        } else if lower.contains("aggrobot") || lower.contains("gekko") || lower.contains("e370fa57-4757-3604-3648-499e1f642d3f") {
            Some("Gekko")
        } else if lower.contains("cable") || lower.contains("deadlock") || lower.contains("cc8b64c8-4b25-4ff9-6e7f-37b4da43d235") {
            Some("Deadlock")
        } else if lower.contains("sequoia") || lower.contains("iso") || lower.contains("0e38b510-41a8-5780-5e8f-568b2a4f2d6c") {
            Some("Iso")
        } else if lower.contains("smonk") || lower.contains("clove") || lower.contains("1dbf2edd-4729-0984-3115-daa5eed44993") {
            Some("Clove")
        } else if lower.contains("cashew") || lower.contains("vyse") || lower.contains("efba5359-4016-a1e5-7626-b1ae76895940") {
            Some("Vyse")
        } else if lower.contains("terra") || lower.contains("tejo") || lower.contains("b444168c-4e35-8076-db47-ef9bf368f384") {
            Some("Tejo")
        } else if lower.contains("glass") || lower.contains("waylay") || lower.contains("df1cb487-4902-002e-5c17-d28e83e78588") {
            Some("Waylay")
        } else if lower.contains("veto") || lower.contains("0f877293-4272-383f-5a8b-72a9069a339c") {
            Some("Veto")
        } else {
            None
        }
    }

    pub fn normalize_valorant_weapon(raw: &str) -> Option<&'static str> {
        let lower = raw.trim().to_lowercase();
        if lower.is_empty() {
            return None;
        }
        if lower.contains("vandal") || lower.contains("rifle_ak") || lower.contains("9c82e19d-4575-0200-1a81-3e800cf872fb") {
            Some("Vandal")
        } else if lower.contains("phantom") || lower.contains("rifle_carbine") || lower.contains("ee8e8d15-496b-07ac-e5f6-8fae5d4c7b1a") {
            Some("Phantom")
        } else if lower.contains("operator") || lower.contains("sniper_bolt") || lower.contains("a03b24d3-4319-996d-0f8c-94bbfba1dfc7") {
            Some("Operator")
        } else if lower.contains("sheriff") || lower.contains("luger") || lower.contains("e336c6b8-418d-9340-d77f-7a9e4cfe0702") {
            Some("Sheriff")
        } else if lower.contains("ghost") || lower.contains("corepistol") || lower.contains("1baa85b4-4c70-1284-64bb-6481dfc3bb4e") {
            Some("Ghost")
        } else if lower.contains("spectre") || lower.contains("smg_mp5") || lower.contains("462080d1-4035-2937-7c09-27aa2a5c27a7") {
            Some("Spectre")
        } else if lower.contains("guardian") || lower.contains("dmr") || lower.contains("4ade7faa-4cf1-8376-95ef-39884480959b") {
            Some("Guardian")
        } else if lower.contains("bulldog") || lower.contains("rifle_burst") || lower.contains("ae3de142-4d85-2547-dd26-4e90bed35cf7") {
            Some("Bulldog")
        } else if lower.contains("marshal") || lower.contains("leversniper") || lower.contains("c4883e50-4494-202c-3ec3-6b8a9284f00b") {
            Some("Marshal")
        } else if lower.contains("outlaw") || lower.contains("doublesniper") || lower.contains("5f0aaf7a-4289-3998-d5ff-eb9a5cf7ef5c") {
            Some("Outlaw")
        } else if lower.contains("judge") || lower.contains("automaticshotgun") || lower.contains("ec845bf4-4f79-ddda-a3da-0db3774b2794") {
            Some("Judge")
        } else if lower.contains("bucky") || lower.contains("pumpshotgun") || lower.contains("910be174-449b-c412-ab22-d0873436b21b") {
            Some("Bucky")
        } else if lower.contains("odin") || lower.contains("heavymachinegun") || lower.contains("63e6c2b6-4a8e-869c-3d4c-e38355226584") {
            Some("Odin")
        } else if lower.contains("ares") || lower.contains("lightmachinegun") || lower.contains("55d8a0f4-4274-ca67-fe2c-06ab45efdf58") {
            Some("Ares")
        } else if lower.contains("stinger") || lower.contains("vector") || lower.contains("f7e1b454-4ad4-1063-ec0a-159e56b58941") {
            Some("Stinger")
        } else if lower.contains("frenzy") || lower.contains("autopistol") || lower.contains("44d4e95c-4157-0037-81b2-17841bf2e8e3") {
            Some("Frenzy")
        } else if lower.contains("shorty") || lower.contains("sawedoff") || lower.contains("42da8ccc-40d5-affc-beec-15aa47b42eda") {
            Some("Shorty")
        } else if lower.contains("classic") || lower.contains("basepistol") || lower.contains("29a0cfab-485b-f5d5-779a-b59f85e204a8") {
            Some("Classic")
        } else if lower.contains("melee") || lower.contains("knife") || lower.contains("2f59173c-4bed-b6c3-2191-dea9b58be9c7") {
            Some("Melee")
        } else {
            None
        }
    }

    pub(crate) fn sync_presence_state(
        &mut self,
        loop_state: &str,
        queue_id: &str,
        prov_flow: &str,
        now: Instant,
    ) -> (bool, bool) {
        let clean = loop_state.trim();
        if clean.is_empty() {
            return (false, false);
        }
        self.presence_loop_state = clean.to_string();
        self.presence_updated_at = Some(now);
        if clean.eq_ignore_ascii_case("INGAME") {
            let was_active = self.presence_match_active;
            self.presence_match_active = true;
            if !was_active {
                self.combat.reset_match();
            }
            self.combat.in_match = true;
            let raw_mode = if !queue_id.is_empty() { queue_id } else { prov_flow };
            let norm_m = crate::stats::models::normalize_game_mode("valorant", raw_mode);
            if !norm_m.is_empty() {
                self.combat.current_mode = norm_m;
            }
            return (!was_active, false);
        }
        if self.presence_match_active {
            self.presence_match_active = false;
            self.combat.in_match = false;
            self.combat.reset_round();
            return (false, true);
        }
        (false, false)
    }

    pub(crate) fn should_defer_log_match_end(&self, now: Instant) -> bool {
        self.presence_match_active
            && self.presence_loop_state.eq_ignore_ascii_case("INGAME")
            && self
                .presence_updated_at
                .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(12))
    }

    pub(crate) fn ingest_line(&mut self, line: &str) -> Vec<EmittedEvent> {
        let mut out = Vec::new();
        let now = Instant::now();

        if let Some(caps) = self.agent_re.captures(line) {
            if let Some(ag) = caps.name("agent").and_then(|m| Self::normalize_valorant_agent(m.as_str())) {
                self.current_agent = ag.to_string();
            }
        }
        if let Some(caps) = self.weapon_re.captures(line) {
            if let Some(wp) = caps.name("weapon").and_then(|m| Self::normalize_valorant_weapon(m.as_str())) {
                self.current_weapon = wp.to_string();
            }
        }

        if let Some(caps) = self.flow_re.captures(line) {
            let from = caps.name("from").map_or("", |m| m.as_str());
            let to = caps.name("to").map_or("", |m| m.as_str());
            let from_game = Self::is_gameplay_state(from);
            let to_game = Self::is_gameplay_state(to);
            let to_lower = to.to_lowercase();

            if !from_game && to_game {
                let norm_to_mode = crate::stats::models::normalize_game_mode("valorant", to);
                let already_active = self.presence_match_active || self.combat.in_match;
                if !already_active {
                    self.combat.reset_match();
                    self.current_weapon.clear();
                    self.bodyshots = 0;
                    self.legshots = 0;
                    self.combat.in_match = true;
                    if !norm_to_mode.is_empty() {
                        self.combat.current_mode = norm_to_mode;
                    }
                    out.push(EmittedEvent {
                        kind: "match.start".into(),
                        confidence: Confidence::Inferred,
                        dedup_key: None,
                        data: json!({
                            "from": scalar(from),
                            "to": scalar(to),
                            "map": self.combat.current_map,
                            "mode": self.combat.current_mode,
                            "line": line,
                        }),
                    });
                } else {
                    self.combat.in_match = true;
                    if !norm_to_mode.is_empty() && self.combat.current_mode.is_empty() {
                        self.combat.current_mode = norm_to_mode;
                    }
                }
                return out;
            } else if from_game && !to_game {
                if self.should_defer_log_match_end(now) {
                    return out;
                }
                let was_in_match = self.combat.in_match;
                self.combat.in_match = false;
                self.combat.current_map.clear();
                self.current_agent.clear();
                self.current_weapon.clear();
                self.combat.reset_round();
                if was_in_match || !self.presence_match_active {
                    out.push(EmittedEvent {
                        kind: "match.end".into(),
                        confidence: Confidence::Inferred,
                        dedup_key: None,
                        data: json!({
                            "from": scalar(from),
                            "to": scalar(to),
                            "line": line,
                        }),
                    });
                }
                return out;
            } else if to_lower.contains("mainmenu")
                || to_lower.contains("lobby")
                || to_lower.contains("waitingtoconnect")
            {
                if self.should_defer_log_match_end(now) {
                    return out;
                }
                if self.combat.in_match {
                    self.combat.in_match = false;
                    self.combat.current_map.clear();
                    self.combat.reset_round();
                    out.push(EmittedEvent {
                        kind: "match.end".into(),
                        confidence: Confidence::Inferred,
                        dedup_key: None,
                        data: json!({
                            "from": scalar(from),
                            "to": scalar(to),
                            "line": line,
                        }),
                    });
                } else {
                    self.combat.current_map.clear();
                    out.push(EmittedEvent {
                        kind: "presence.update".into(),
                        confidence: Confidence::Inferred,
                        dedup_key: None,
                        data: json!({
                            "session_loop_state": "MENUS",
                            "map": "",
                        }),
                    });
                }
                return out;
            }
        }

        if let Some(caps) = self.map_re.captures(line) {
            let raw_map = caps.name("map").map_or("", |m| m.as_str().trim());
            let lower = raw_map.to_lowercase();
            if lower.contains("mainmenu") || lower.contains("lobby") {
                if self.should_defer_log_match_end(now) {
                    return out;
                }
                self.combat.current_map.clear();
                if self.combat.in_match {
                    self.combat.in_match = false;
                    self.combat.reset_round();
                    out.push(EmittedEvent {
                        kind: "match.end".into(),
                        confidence: Confidence::Inferred,
                        dedup_key: None,
                        data: json!({
                            "map": raw_map,
                            "line": line,
                        }),
                    });
                } else {
                    out.push(EmittedEvent {
                        kind: "presence.update".into(),
                        confidence: Confidence::Inferred,
                        dedup_key: None,
                        data: json!({
                            "session_loop_state": "MENUS",
                            "map": "",
                        }),
                    });
                }
                return out;
            }
            if let Some(clean_map) = Self::normalize_valorant_map(raw_map) {
                self.combat.current_map = clean_map.to_owned();
                out.push(EmittedEvent {
                    kind: "match.map_load".into(),
                    confidence: Confidence::Inferred,
                    dedup_key: None,
                    data: json!({
                        "map": clean_map,
                        "raw_map": raw_map,
                        "line": line,
                    }),
                });
                if !self.combat.in_match {
                    self.combat.in_match = true;
                    self.combat.reset_match();
                    self.combat.current_map = clean_map.to_owned();
                    out.push(EmittedEvent {
                        kind: "match.start".into(),
                        confidence: Confidence::Inferred,
                        dedup_key: None,
                        data: json!({
                            "map": clean_map,
                            "raw_map": raw_map,
                            "line": line,
                        }),
                    });
                }
            }
            return out;
        }

        if let Some(caps) = self.round_end_re.captures(line) {
            let round = caps
                .name("round")
                .or_else(|| caps.name("round_alt"))
                .map_or("", |m| m.as_str());
            let mut evs = self.combat.record_round_end(Some(round), None);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    obj.insert("round".into(), scalar(round));
                    obj.insert("line".into(), json!(line));
                }
            }
            out.extend(evs);
            return out;
        }

        if self.round_start_re.is_match(line) {
            self.combat.reset_round();
            if line.to_ascii_lowercase().contains("buyphase") {
                self.combat
                    .suppress_hud_for(std::time::Duration::from_millis(14_000), Instant::now());
            } else {
                self.combat.clear_hud_suppression();
            }
            out.push(EmittedEvent {
                kind: "round.start".into(),
                confidence: Confidence::Inferred,
                dedup_key: None,
                data: json!({
                    "round": self.combat.current_round,
                    "line": line,
                }),
            });
            return out;
        }

        if self.plant_re.is_match(line) {
            self.combat.seq = self.combat.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "bomb.planted".into(),
                confidence: Confidence::Inferred,
                dedup_key: Some(format!("val_plant:{}:{}", self.combat.current_round, self.combat.seq)),
                data: json!({
                    "round": self.combat.current_round,
                    "by_local": true,
                    "line": line,
                }),
            });
            return out;
        }

        if self.defuse_re.is_match(line) {
            self.combat.seq = self.combat.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "bomb.defused".into(),
                confidence: Confidence::Inferred,
                dedup_key: Some(format!("val_defuse:{}:{}", self.combat.current_round, self.combat.seq)),
                data: json!({
                    "round": self.combat.current_round,
                    "by_local": true,
                    "line": line,
                }),
            });
            return out;
        }

        if self.death_re.is_match(line) {
            let mut ev = self.combat.record_death("log");
            if let Some(obj) = ev.data.as_object_mut() {
                if !self.current_agent.is_empty() {
                    obj.insert("hero".into(), json!(self.current_agent));
                }
                obj.insert("line".into(), json!(line));
            }
            out.push(ev);
            return out;
        }

        self.combat.check_round_safety_reset(now_ms());
        let is_respawn_or_unscoped = self.combat.current_mode.eq_ignore_ascii_case("Deathmatch")
            || self.combat.current_mode.eq_ignore_ascii_case("Team Deathmatch")
            || self.combat.current_mode.eq_ignore_ascii_case("Shooting Range")
            || self.combat.current_mode.eq_ignore_ascii_case("Escalation");
        if is_respawn_or_unscoped {
            self.combat.died_in_round = false;
        }
        let line_lower = line.to_ascii_lowercase();
        let non_local_actor = line_lower.contains("remote")
            || line_lower.contains("otherplayer")
            || line_lower.contains("ally")
            || line_lower.contains("spectat");
        if crate::tracker::is_combat_noise_filter_enabled()
            && (is_non_local_or_noise_combat_line(line) || non_local_actor)
        {
            if crate::recorder::engine::diag::should_emit_diag() {
                crate::recorder::engine::diag::log_event_suppression_throttled(
                    "val_combat_noise",
                    15_000,
                    "valorant",
                    "combat.log_line",
                    "log",
                    "combat_noise_filter",
                    &crate::tracker::current_live_phase(),
                    &format!("non_local_actor={non_local_actor}"),
                );
            }
            return out;
        }

        if self.headshot_re.is_match(line) {
            let mut evs = self.combat.record_kill(true, "log", now);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    if !self.current_agent.is_empty() {
                        obj.insert("hero".into(), json!(self.current_agent));
                    }
                    if !self.current_weapon.is_empty() {
                        obj.insert("weapon".into(), json!(self.current_weapon));
                    }
                    obj.insert("by_local".into(), json!(true));
                    obj.insert("line".into(), json!(line));
                }
            }
            out.extend(evs);
            return out;
        }

        if self.kill_re.is_match(line) {
            let is_leg = self.legshot_re.is_match(line);
            if is_leg {
                self.legshots = self.legshots.saturating_add(1);
            } else {
                self.bodyshots = self.bodyshots.saturating_add(1);
            }
            let mut evs = self.combat.record_kill(false, "log", now);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    if !self.current_agent.is_empty() {
                        obj.insert("hero".into(), json!(self.current_agent));
                    }
                    if !self.current_weapon.is_empty() {
                        obj.insert("weapon".into(), json!(self.current_weapon));
                    }
                    obj.insert("by_local".into(), json!(true));
                    obj.insert("legshot".into(), json!(is_leg));
                    obj.insert("line".into(), json!(line));
                }
            }
            out.extend(evs);
            return out;
        }

        if self.ace_re.is_match(line) {
            if !self.combat.ace_emitted && self.combat.round_kills >= 5 {
                let count = self.combat.round_kills;
                out.push(self.combat.emit_ace(
                    count,
                    "val_ace",
                    json!({
                        "round": self.combat.current_round,
                        "round_kills": count,
                        "count": count,
                        "line": line,
                    }),
                ));
            }
            return out;
        }

        if let Some(hit) = match_combat_fallback_chain("valorant", line, false, false) {
            match hit.kind {
                FallbackCombatKind::Death => out.push(self.combat.record_death("log_fallback")),
                FallbackCombatKind::Kill => out.extend(self.combat.record_kill(false, "log_fallback", now)),
            }
            return out;
        }

        if self.clutch_re.is_match(line) {
            if !self.combat.clutch_emitted
                && !self.combat.died_in_round
                && self.combat.round_kills >= 1
            {
                let count = self.combat.round_kills;
                out.push(self.combat.emit_clutch(
                    count,
                    "val_clutch",
                    json!({
                        "round": self.combat.current_round,
                        "round_kills": count,
                        "count": count,
                        "won": true,
                        "line": line,
                    }),
                ));
            }
            return out;
        }

        if self.assist_re.is_match(line) {
            let mut ev = self.combat.record_assist("log");
            if let Some(obj) = ev.data.as_object_mut() {
                obj.insert("line".into(), json!(line));
            }
            out.push(ev);
            return out;
        }

        out
    }
}

pub struct CallOfDutyTracker {
    pub(crate) combat: CombatHighlightTracker,
    match_start_re: Regex,
    match_end_re: Regex,
    round_start_re: Regex,
    round_end_re: Regex,
    kill_re: Regex,
    death_re: Regex,
    assist_re: Regex,
    headshot_re: Regex,
    downed_re: Regex,
    multikill_re: Regex,
    clutch_win_re: Regex,
    bomb_plant_re: Regex,
    bomb_defuse_re: Regex,
}

impl Default for CallOfDutyTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl CallOfDutyTracker {
    pub fn new() -> Self {
        Self {
            combat: CombatHighlightTracker::for_game("warzone"),
            match_start_re: compile_re(
                r"(?i)(?:MatchStart|LoadingMap|GameState\s*[:=]\s*InProgress|dvar\s+ui_mapname|StartMatch)(?:[^\r\n]*?\bmap[=:\s]+(?P<map>[A-Za-z0-9_/-]+))?(?:[^\r\n]*?\b(?:mode|gametype)[=:\s]+(?P<mode>[A-Za-z0-9_-]+))?",
            ),
            match_end_re: compile_re(
                r"(?i)(?:MatchEnd|GameOver|MatchComplete|PostGame|Victory|Defeat|WarzoneVictory)(?:.*?(?:result|outcome|won)[=:\s]+(?P<won>true|false|1|0|win|loss))?",
            ),
            round_start_re: compile_re(
                r"(?i)(?:RoundStart|BeginRound|SD_RoundStart)(?:.*?round[=:\s]+(?P<round>[0-9]+))?",
            ),
            round_end_re: compile_re(
                r"(?i)(?:RoundEnd|EndRound|SD_RoundEnd)(?:.*?round[=:\s]+(?P<round>[0-9]+))?(?:.*?(?:won|winner)[=:\s]+(?P<won>true|false|1|0|allies|axis))?",
            ),
            kill_re: compile_re(
                r"(?i)(?:PlayerKill|EnemyKilled|EliminatedEnemy|ConfirmKill|Ekia|LocalPlayerKill|KillEvent|ScoreEvent_Kill)(?:.*?weapon[=:\s]+(?P<weapon>[A-Za-z0-9_-]+))?",
            ),
            death_re: compile_re(
                r"(?i)(?:LocalPlayerDeath|PlayerDied|KilledByEnemy|OnLocalPlayerDied|DeathEvent)",
            ),
            assist_re: compile_re(
                r"(?i)(?:PlayerAssist|KillAssist|ScoreEvent_Assist|AssistBonus)",
            ),
            headshot_re: compile_re(
                r"(?i)(?:HeadshotKill|Headshot|ScoreEvent_Headshot|HitLoc_Head)(?:.*?weapon[=:\s]+(?P<weapon>[A-Za-z0-9_-]+))?",
            ),
            downed_re: compile_re(
                r"(?i)(?:EnemyDowned|PlayerDowned|DownedEnemy|WhiteArmorBreakKill|TeamWipe)",
            ),
            multikill_re: compile_re(
                r"(?i)(?P<tier>DoubleKill|TripleKill|FuryKill|FrenzyKill|MegaKill|UltraKill|KillChain|MultiKill)",
            ),
            clutch_win_re: compile_re(
                r"(?i)(?:WarzoneVictory|SearchAndDestroyClutch|LastAliveWin|ClutchMedal|NuclearMedal|ViciousMedal)",
            ),
            bomb_plant_re: compile_re(
                r"(?i)(?:BombPlanted|SD_BombPlanted|PlantedBomb)",
            ),
            bomb_defuse_re: compile_re(
                r"(?i)(?:BombDefused|SD_BombDefused|DefusedBomb)",
            ),
        }
    }

    pub fn ingest_line(&mut self, line: &str) -> Vec<EmittedEvent> {
        let mut out = Vec::new();
        let now = Instant::now();

        if self.clutch_win_re.is_match(line) {
            let is_victory = line.to_lowercase().contains("victory");
            if is_victory {
                self.combat.in_match = false;
                out.push(EmittedEvent {
                    kind: "player.mvp".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: Some(format!("cod_victory_mvp:{}", self.combat.seq)),
                    data: json!({ "victory": true, "by_local": true, "line": line }),
                });
                out.push(EmittedEvent {
                    kind: "match.end".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: None,
                    data: json!({ "won": true, "line": line }),
                });
            }
            return out;
        }

        if let Some(caps) = self.match_start_re.captures(line) {
            let raw_map_opt = caps
                .name("map")
                .map(|m| m.as_str().trim())
                .filter(|s| !s.is_empty());
            if let Some(rm) = raw_map_opt {
                let low = rm.to_lowercase();
                if low.starts_with("init")
                    || low.contains("lobby")
                    || low.contains("frontend")
                    || low.contains("mainmenu")
                    || low == "none"
                {
                    return out;
                }
            } else if line.to_lowercase().contains("loadingmap") {
                return out;
            }
            let map = raw_map_opt.unwrap_or("Urzikstan");
            let mode = caps
                .name("mode")
                .map(|m| m.as_str().trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("Multiplayer");
            self.combat.reset_match();
            self.combat.in_match = true;
            self.combat.current_map = map.to_string();
            self.combat.current_mode = mode.to_string();
            out.push(EmittedEvent {
                kind: "presence.update".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "map": map,
                    "mode": mode,
                    "state": "In Match",
                }),
            });
            out.push(EmittedEvent {
                kind: "match.start".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "map": map,
                    "mode": mode,
                    "line": line,
                }),
            });
            return out;
        }

        if let Some(caps) = self.round_start_re.captures(line) {
            if let Some(r) = caps.name("round").and_then(|m| m.as_str().parse::<u32>().ok()) {
                self.combat.current_round = r;
            }
            self.combat.reset_round();
            out.push(EmittedEvent {
                kind: "round.start".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "round": self.combat.current_round,
                    "line": line,
                }),
            });
            return out;
        }

        if let Some(caps) = self.round_end_re.captures(line) {
            let round_str = caps.name("round").map(|m| m.as_str());
            let won = caps.name("won").map(|m| {
                matches!(
                    m.as_str().to_lowercase().as_str(),
                    "true" | "1" | "win" | "allies"
                )
            });
            out.extend(self.combat.record_round_end(round_str, won));
            return out;
        }

        if self.bomb_plant_re.is_match(line) {
            self.combat.seq = self.combat.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "bomb.planted".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("cod_plant:{}", self.combat.seq)),
                data: json!({ "round": self.combat.current_round, "by_local": true, "line": line }),
            });
            return out;
        }

        if self.bomb_defuse_re.is_match(line) {
            self.combat.seq = self.combat.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "bomb.defused".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("cod_defuse:{}", self.combat.seq)),
                data: json!({ "round": self.combat.current_round, "by_local": true, "line": line }),
            });
            return out;
        }

        if let Some(caps) = self.headshot_re.captures(line) {
            let weapon = caps.name("weapon").map(|m| m.as_str()).unwrap_or("");
            let mut evs = self.combat.record_kill(true, "log", now);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    if !weapon.is_empty() {
                        obj.insert("weapon".into(), json!(weapon));
                    }
                    obj.insert("line".into(), json!(line));
                }
            }
            out.extend(evs);
            return out;
        }

        if let Some(caps) = (!is_non_local_or_noise_combat_line(line)).then(|| self.kill_re.captures(line)).flatten() {
            let weapon = caps.name("weapon").map(|m| m.as_str()).unwrap_or("");
            let mut evs = self.combat.record_kill(false, "log", now);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    if !weapon.is_empty() {
                        obj.insert("weapon".into(), json!(weapon));
                    }
                    obj.insert("line".into(), json!(line));
                }
            }
            out.extend(evs);
            return out;
        }

        if self.downed_re.is_match(line) {
            let is_team_wipe = line.to_lowercase().contains("teamwipe");
            let mut evs = self.combat.record_knockdown("log", now);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    obj.insert("downed".into(), json!(true));
                    obj.insert("team_wipe".into(), json!(is_team_wipe));
                    obj.insert("line".into(), json!(line));
                }
            }
            out.extend(evs);
            if is_team_wipe && !self.combat.clutch_emitted {
                let count = self.combat.round_kills.max(1);
                out.push(self.combat.emit_clutch(
                    count,
                    "cod_wipe",
                    json!({
                        "team_wipe": true,
                        "count": count,
                        "line": line,
                    }),
                ));
            }
            return out;
        }

        if let Some(caps) = self.multikill_re.captures(line) {
            let tier = caps.name("tier").map_or("", |m| m.as_str()).to_lowercase();
            let count = match tier.as_str() {
                "doublekill" => 2,
                "triplekill" => 3,
                "furykill" => 4,
                "frenzykill" => 5,
                "megakill" => 6,
                "ultrakill" => 7,
                "killchain" => 8,
                _ => self.combat.streak_kills.max(2),
            };
            out.push(self.combat.emit_multikill(
                count,
                "cod_mk",
                json!({
                    "count": count,
                    "tier": tier,
                    "line": line,
                }),
            ));
            return out;
        }

        if self.death_re.is_match(line) {
            let mut ev = self.combat.record_death("log");
            if let Some(obj) = ev.data.as_object_mut() {
                obj.insert("line".into(), json!(line));
            }
            out.push(ev);
            return out;
        }

        if self.assist_re.is_match(line) {
            let mut ev = self.combat.record_assist("log");
            if let Some(obj) = ev.data.as_object_mut() {
                obj.insert("line".into(), json!(line));
            }
            out.push(ev);
            return out;
        }

        if let Some(caps) = self.match_end_re.captures(line) {
            self.combat.in_match = false;
            let won = caps.name("won").map(|m| {
                matches!(m.as_str().to_lowercase().as_str(), "true" | "1" | "win")
            });
            out.push(EmittedEvent {
                kind: "match.end".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "won": won,
                    "total_kills": self.combat.total_kills,
                    "total_deaths": self.combat.total_deaths,
                    "total_assists": self.combat.total_assists,
                    "line": line,
                }),
            });
            return out;
        }

        if let Some(hit) = match_combat_fallback_chain("call_of_duty", line, false, false) {
            match hit.kind {
                FallbackCombatKind::Death => out.push(self.combat.record_death("log_fallback")),
                FallbackCombatKind::Kill => out.extend(self.combat.record_kill(false, "log_fallback", now)),
            }
            return out;
        }

        out
    }
}

pub(crate) use crate::games::detection::upsert_ini;

pub struct FortniteTracker {
    pub(crate) combat: CombatHighlightTracker,
    state_re: Regex,
    playlist_re: Regex,
    map_re: Regex,
    elim_re: Regex,
    death_re: Regex,
    assist_re: Regex,
    knock_re: Regex,
    headshot_re: Regex,
    win_re: Regex,
}

impl Default for FortniteTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FortniteTracker {
    pub fn new() -> Self {
        Self {
            combat: CombatHighlightTracker::for_game("fortnite"),
            state_re: compile_re(
                r"LogGameState:\s*Match State Changed from (?P<from>[A-Za-z0-9_]+) to (?P<to>[A-Za-z0-9_]+)",
            ),
            playlist_re: compile_re(
                r"(?i)(?:LogPlaylistManager|LogFort|LogAthena|Playlist).*?(?P<playlist>Playlist_[A-Za-z0-9_]+|ZeroBuild|NoBuild|Habanero|Reload|Ballistic|Showdown|BattleRoyale)",
            ),
            map_re: compile_re(
                r"(?i)(?:LogNet:\s*Browse:|LogLoad:\s*LoadMap:)\s*(?P<map>[A-Za-z0-9_/-]+)",
            ),
            elim_re: compile_re(
                r"(?i)(?:LogFort|LogAthena|LogFortElimination|FortPlayerControllerAthena|FortPlayerStateAthena).*?(?:ClientReceiveKillNotification|OnKilledPlayer|EliminatedPlayer|PlayerEliminated|NotifyPlayerEliminated|PlayEliminationAudio|ConfirmedElimination|LocalPlayerEliminatedEnemy|KillScore)",
            ),
            death_re: compile_re(
                r"(?i)(?:LogFort|LogAthena|FortPlayerPawnAthena|FortPlayerControllerAthena).*?(?:LocalPlayerDied|OnLocalPlayerDied|ClientNotifyPawnDied|EliminatedBy)",
            ),
            assist_re: compile_re(
                r"(?i)(?:LogFort|LogAthena|FortPlayerControllerAthena).*?(?:AssistElimination|KillAssist|AssistScore)",
            ),
            knock_re: compile_re(
                r"(?i)(?:LogFort|LogAthena|FortPlayerPawnAthena|FortPlayerControllerAthena).*?(?:OnEnterDBNO|EnemyDowned|PlayerKnockedDown|ClientNotifyPawnDowned|KnockdownScore)",
            ),
            headshot_re: compile_re(
                r"(?i)(?:LogFort|LogAthena|FortPlayerControllerAthena).*?(?:Headshot|CriticalKill|bIsHeadshot=true|HeadshotElimination)",
            ),
            win_re: compile_re(
                r"(?i)(?:LogFort|LogAthena|AthenaMatchReport|FortPlayerControllerAthena).*?(?:OnMatchWon|VictoryRoyale|PlayVictoryRoyale|ClientNotifyWon|Placement[:=]\s*1\b)",
            ),
        }
    }

    fn normalize_playlist(raw: &str) -> String {
        let lower = raw.to_lowercase();
        if lower.contains("nobuild") || lower.contains("zerobuild") {
            if lower.contains("duo") {
                "Zero Build Duos".into()
            } else if lower.contains("trio") {
                "Zero Build Trios".into()
            } else if lower.contains("squad") {
                "Zero Build Squads".into()
            } else {
                "Zero Build".into()
            }
        } else if lower.contains("habanero") || lower.contains("showdown") {
            "Ranked Battle Royale".into()
        } else if lower.contains("reload") || lower.contains("punchberry") {
            "Fortnite Reload".into()
        } else if lower.contains("ballistic") || lower.contains("feral") {
            "Fortnite Ballistic".into()
        } else if lower.contains("solo") {
            "Battle Royale Solo".into()
        } else if lower.contains("duo") {
            "Battle Royale Duos".into()
        } else if lower.contains("trio") {
            "Battle Royale Trios".into()
        } else if lower.contains("squad") {
            "Battle Royale Squads".into()
        } else if lower.contains("playground") || lower.contains("creative") {
            "Creative".into()
        } else {
            "Battle Royale".into()
        }
    }

    pub fn ingest_line(&mut self, line: &str) -> Vec<EmittedEvent> {
        let mut out = Vec::new();
        let now = Instant::now();

        if let Some(caps) = self.playlist_re.captures(line) {
            let raw_pl = caps.name("playlist").map_or("", |m| m.as_str());
            let clean_mode = Self::normalize_playlist(raw_pl);
            self.combat.current_mode = clean_mode.clone();
            out.push(EmittedEvent {
                kind: "presence.update".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "mode": clean_mode,
                    "playlist": raw_pl,
                    "map": if self.combat.current_map.is_empty() { "Battle Royale Island" } else { &self.combat.current_map },
                }),
            });
        }

        if let Some(caps) = self.map_re.captures(line) {
            let m_raw = caps.name("map").map_or("", |m| m.as_str());
            let lower = m_raw.to_lowercase();
            if lower.contains("frontend") || lower.contains("lobby") {
                if self.combat.in_match {
                    self.combat.in_match = false;
                    out.push(EmittedEvent {
                        kind: "match.end".into(),
                        confidence: Confidence::Inferred,
                        dedup_key: None,
                        data: json!({ "map": m_raw, "line": line }),
                    });
                }
            } else if lower.contains("athena")
                || lower.contains("apollo")
                || lower.contains("artemis")
                || lower.contains("asteria")
                || lower.contains("helios")
                || lower.contains("hermes")
                || lower.contains("terrain")
            {
                self.combat.current_map = "Battle Royale Island".into();
            }
        }

        if let Some(caps) = self.state_re.captures(line) {
            let from = caps.name("from").map_or("", |m| m.as_str());
            let to = caps.name("to").map_or("", |m| m.as_str());
            if to == "InProgress" && from != "InProgress" {
                self.combat.reset_match();
                self.combat.in_match = true;
                if self.combat.current_map.is_empty() {
                    self.combat.current_map = "Battle Royale Island".into();
                }
                if self.combat.current_mode.is_empty() {
                    self.combat.current_mode = "Battle Royale".into();
                }
                out.push(EmittedEvent {
                    kind: "presence.update".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: None,
                    data: json!({
                        "map": self.combat.current_map,
                        "mode": self.combat.current_mode,
                        "state": "InProgress",
                    }),
                });
                out.push(EmittedEvent {
                    kind: "match.start".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: None,
                    data: json!({
                        "from": from,
                        "to": to,
                        "map": self.combat.current_map,
                        "mode": self.combat.current_mode,
                        "line": line,
                    }),
                });
                return out;
            } else if from == "InProgress"
                && matches!(to, "WaitingPostMatch" | "LeavingMap" | "Aborted")
            {
                self.combat.in_match = false;
                out.push(EmittedEvent {
                    kind: "match.end".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: None,
                    data: json!({
                        "from": from,
                        "to": to,
                        "total_kills": self.combat.total_kills,
                        "line": line,
                    }),
                });
                return out;
            }
        }

        if self.win_re.is_match(line) {
            self.combat.in_match = false;
            self.combat.seq = self.combat.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "player.mvp".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("fn_win_mvp:{}", self.combat.seq)),
                data: json!({
                    "victory_royale": true,
                    "total_kills": self.combat.total_kills,
                    "by_local": true,
                    "line": line,
                }),
            });
            out.push(EmittedEvent {
                kind: "match.end".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "won": true,
                    "victory_royale": true,
                    "total_kills": self.combat.total_kills,
                    "line": line,
                }),
            });
            return out;
        }

        if self.headshot_re.is_match(line) {
            let mut evs = self.combat.record_kill(true, "log", now);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    obj.insert("line".into(), json!(line));
                }
            }
            out.extend(evs);
            return out;
        }

        if self.elim_re.is_match(line) {
            let mut evs = self.combat.record_kill(false, "log", now);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    obj.insert("line".into(), json!(line));
                }
            }
            out.extend(evs);
            return out;
        }

        if self.knock_re.is_match(line) {
            let mut evs = self.combat.record_knockdown("log", now);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    obj.insert("knockdown".into(), json!(true));
                    obj.insert("line".into(), json!(line));
                }
            }
            out.extend(evs);
            return out;
        }

        if self.death_re.is_match(line) {
            let mut ev = self.combat.record_death("log");
            if let Some(obj) = ev.data.as_object_mut() {
                obj.insert("line".into(), json!(line));
            }
            out.push(ev);
            return out;
        }

        if self.assist_re.is_match(line) {
            let mut ev = self.combat.record_assist("log");
            if let Some(obj) = ev.data.as_object_mut() {
                obj.insert("line".into(), json!(line));
            }
            out.push(ev);
            return out;
        }

        if let Some(hit) = match_combat_fallback_chain("fortnite", line, false, false) {
            match hit.kind {
                FallbackCombatKind::Death => out.push(self.combat.record_death("log_fallback")),
                FallbackCombatKind::Kill => out.extend(self.combat.record_kill(false, "log_fallback", now)),
            }
            return out;
        }

        out
    }
}

pub struct ApexTracker {
    pub(crate) combat: CombatHighlightTracker,
    pub(crate) local_name: String,
    pub(crate) local_legend: String,
    identity_checked: bool,
    line_start_re: Regex,
    line_kill_re: Regex,
    line_down_re: Regex,
    line_win_re: Regex,
}

impl Default for ApexTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ApexTracker {
    pub fn new() -> Self {
        Self {
            combat: CombatHighlightTracker::for_game("apex_legends"),
            local_name: String::new(),
            local_legend: String::new(),
            identity_checked: false,
            line_start_re: compile_re(
                r"(?i)(?:MATCH_START|matchSetup|LoadingLevel|LoadMap)(?:[^\r\n]*?\bmap[=:\s]+(?P<map>[A-Za-z0-9_/-]+))?(?:[^\r\n]*?\bplaylist[=:\s]+(?P<mode>[A-Za-z0-9_ -]+))?",
            ),
            line_kill_re: compile_re(
                r"(?i)(?:PLAYER_KILLED|playerKilled|EliminatedEnemy|ConfirmKill)(?:.*?weapon[=:\s]+(?P<weapon>[A-Za-z0-9_-]+))?(?:.*?headshot[=:\s]+(?P<hs>true|1))?",
            ),
            line_down_re: compile_re(
                r"(?i)(?:PLAYER_DOWNED|playerDowned|EnemyDowned|KnockedDown)(?:.*?weapon[=:\s]+(?P<weapon>[A-Za-z0-9_-]+))?",
            ),
            line_win_re: compile_re(
                r"(?i)(?:APEX_CHAMPION|MatchWinner|SquadEliminated.*placement[=:\s]+1\b|WinnerDetermined)",
            ),
        }
    }

    pub fn normalize_apex_map(raw: &str) -> String {
        let lower = raw.to_lowercase();
        if lower.contains("canyonlands") || lower.contains("kings_canyon") {
            "Kings Canyon".into()
        } else if lower.contains("desertlands") || lower.contains("worlds_edge") {
            "World's Edge".into()
        } else if lower.contains("olympus") {
            "Olympus".into()
        } else if lower.contains("tropic_island") || lower.contains("storm_point") {
            "Storm Point".into()
        } else if lower.contains("divided_moon") || lower.contains("broken_moon") {
            "Broken Moon".into()
        } else if lower.contains("district") {
            "E-District".into()
        } else if lower.contains("freedm") || lower.contains("thunderdome") {
            "Thunderdome".into()
        } else {
            raw.to_string()
        }
    }

    fn ensure_local_name(&mut self) {
        if !self.local_name.is_empty() || self.identity_checked {
            return;
        }
        self.identity_checked = true;
        let ids = crate::core::identity::discover_all_local_identities();
        if let Some(name) = crate::core::identity::resolve_identity_for_game("apex_legends", &ids) {
            let base = name.split('#').next().unwrap_or(&name).trim();
            if !base.is_empty() {
                self.local_name = base.to_string();
            }
        }
    }

    fn is_local_actor(&self, actor: &Value) -> bool {
        if self.local_name.is_empty() {
            return false;
        }
        let name = actor
            .get("name")
            .or_else(|| actor.get("playerName"))
            .and_then(Value::as_str)
            .or_else(|| actor.as_str())
            .unwrap_or("");
        name.is_empty() || name.eq_ignore_ascii_case(&self.local_name)
    }

    pub fn ingest_json(&mut self, v: &Value) -> Vec<EmittedEvent> {
        let mut out = Vec::new();
        if let Some(arr) = v.as_array() {
            for item in arr {
                out.extend(self.ingest_json(item));
            }
            return out;
        }
        if let Some(events_arr) = v.get("events").and_then(Value::as_array) {
            for item in events_arr {
                out.extend(self.ingest_json(item));
            }
            return out;
        }

        let category = text(v, "/category")
            .chars()
            .collect::<String>();
        let cat = if !category.is_empty() {
            category
        } else if !text(v, "/event").is_empty() {
            text(v, "/event")
        } else if v.get("matchSetup").is_some() {
            "matchSetup".into()
        } else if v.get("gameStateChanged").is_some() {
            "gameStateChanged".into()
        } else if v.get("playerKilled").is_some() {
            "playerKilled".into()
        } else if v.get("playerDowned").is_some() {
            "playerDowned".into()
        } else if v.get("characterSelected").is_some() {
            "characterSelected".into()
        } else if v.get("squadEliminated").is_some() {
            "squadEliminated".into()
        } else {
            String::new()
        };

        let inner = v.get(&cat).unwrap_or(v);
        let now = Instant::now();

        match cat.as_str() {
            "init" => {
                return out;
            }
            "matchSetup" => {
                let raw_map = text(inner, "/map");
                let low_map = raw_map.to_lowercase();
                if low_map.contains("lobby")
                    || low_map.contains("staging")
                    || low_map.starts_with("init")
                    || low_map.contains("frontend")
                {
                    self.combat.in_match = false;
                    self.combat.current_map.clear();
                    out.push(EmittedEvent {
                        kind: "presence.update".into(),
                        confidence: Confidence::Confirmed,
                        dedup_key: None,
                        data: json!({
                            "session_loop_state": "MENUS",
                            "map": "",
                        }),
                    });
                    return out;
                }
                let clean_map = if raw_map.is_empty() {
                    "World's Edge".into()
                } else {
                    Self::normalize_apex_map(&raw_map)
                };
                let mode = {
                    let pl = text(inner, "/playlistName");
                    if pl.is_empty() {
                        text(inner, "/playlistDesc")
                    } else {
                        pl
                    }
                };
                self.combat.reset_match();
                self.combat.in_match = true;
                self.combat.current_map = clean_map.clone();
                self.combat.current_mode = if mode.is_empty() {
                    "Battle Royale".into()
                } else {
                    mode.clone()
                };
                out.push(EmittedEvent {
                    kind: "presence.update".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: None,
                    data: json!({
                        "map": clean_map,
                        "mode": self.combat.current_mode,
                        "hero": self.local_legend,
                        "state": "In Match",
                    }),
                });
                out.push(EmittedEvent {
                    kind: "match.start".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: None,
                    data: json!({
                        "map": clean_map,
                        "mode": self.combat.current_mode,
                    }),
                });
            }
            "characterSelected" => {
                let p_name = text(inner, "/player/name");
                let character = text(inner, "/player/character")
                    .or_else_non_empty(|| text(inner, "/character"));
                if !p_name.is_empty() && self.local_name.is_empty() {
                    self.local_name = p_name;
                }
                if !character.is_empty() {
                    self.local_legend = character.clone();
                    out.push(EmittedEvent {
                        kind: "presence.update".into(),
                        confidence: Confidence::Confirmed,
                        dedup_key: None,
                        data: json!({
                            "hero": character,
                            "map": self.combat.current_map,
                            "mode": self.combat.current_mode,
                        }),
                    });
                }
            }
            "gameStateChanged" => {
                let state = text(inner, "/state");
                if state.eq_ignore_ascii_case("Playing") && !self.combat.in_match {
                    self.combat.reset_match();
                    self.combat.in_match = true;
                    out.push(EmittedEvent {
                        kind: "match.start".into(),
                        confidence: Confidence::Confirmed,
                        dedup_key: None,
                        data: json!({ "state": state }),
                    });
                } else if matches!(
                    state.as_str(),
                    "Resolution" | "Postmatch" | "Prematch"
                ) && self.combat.in_match
                    && state != "Prematch"
                {
                    self.combat.in_match = false;
                    out.push(EmittedEvent {
                        kind: "match.end".into(),
                        confidence: Confidence::Confirmed,
                        dedup_key: None,
                        data: json!({
                            "state": state,
                            "total_kills": self.combat.total_kills,
                        }),
                    });
                }
            }
            "playerKilled" => {
                self.ensure_local_name();
                let attacker = inner
                    .get("attacker")
                    .or_else(|| inner.get("awardedTo"))
                    .unwrap_or(&Value::Null);
                let victim = inner.get("victim").unwrap_or(&Value::Null);
                let victim_is_local = !self.local_name.is_empty() && self.is_local_actor(victim);
                let by_local = opt_bool(inner, "/by_local").unwrap_or_else(|| self.is_local_actor(attacker));
                if victim_is_local && !by_local {
                    out.push(self.combat.record_death("log"));
                } else if by_local {
                    let identity_known = opt_bool(inner, "/by_local").is_some()
                        || !self.local_name.is_empty();
                    let weapon = text(inner, "/weapon");
                    let headshot = opt_bool(inner, "/headshot").unwrap_or(false);
                    let legend = text(attacker, "/character")
                        .or_else_non_empty(|| self.local_legend.clone());
                    let mut evs = self.combat.record_kill(headshot, "log", now);
                    for ev in &mut evs {
                        if !identity_known {
                            ev.confidence = Confidence::Inferred;
                        }
                        if let Some(obj) = ev.data.as_object_mut() {
                            if !identity_known {
                                obj.insert("identity_known".into(), json!(false));
                            }
                            if !weapon.is_empty() {
                                obj.insert("weapon".into(), json!(weapon));
                            }
                            if !legend.is_empty() {
                                obj.insert("hero".into(), json!(legend));
                            }
                        }
                    }
                    out.extend(evs);
                    if self.combat.round_kills >= 3 && !self.combat.clutch_emitted {
                        let rk = self.combat.round_kills;
                        self.combat.clutch_emitted = true;
                        self.combat.seq = self.combat.seq.wrapping_add(1);
                        out.push(EmittedEvent {
                            kind: "player.squad_wipe".into(),
                            confidence: Confidence::Confirmed,
                            dedup_key: Some(format!("apex_squad_wipe:{}:{}", self.combat.current_round, self.combat.seq)),
                            data: json!({
                                "squad_wipe": true,
                                "count": rk,
                                "weapon": weapon,
                                "by_local": true,
                            }),
                        });
                    }
                }
            }
            "playerDowned" => {
                self.ensure_local_name();
                let attacker = inner.get("attacker").unwrap_or(&Value::Null);
                if self.is_local_actor(attacker) {
                    let identity_known = !self.local_name.is_empty();
                    let weapon = text(inner, "/weapon");
                    let mut evs = self.combat.record_knockdown("log", now);
                    for ev in &mut evs {
                        if !identity_known {
                            ev.confidence = Confidence::Inferred;
                        }
                        if let Some(obj) = ev.data.as_object_mut() {
                            if !identity_known {
                                obj.insert("identity_known".into(), json!(false));
                            }
                            if !weapon.is_empty() {
                                obj.insert("weapon".into(), json!(weapon));
                            }
                        }
                    }
                    out.extend(evs);
                }
            }
            "playerAssist" => {
                self.ensure_local_name();
                let assistant = inner.get("assistant").unwrap_or(&Value::Null);
                if self.is_local_actor(assistant) {
                    self.combat.seq = self.combat.seq.wrapping_add(1);
                    out.push(EmittedEvent {
                        kind: "player.assist".into(),
                        confidence: Confidence::Confirmed,
                        dedup_key: Some(format!("apex_assist:{}", self.combat.seq)),
                        data: json!({ "count": 1 }),
                    });
                }
            }
            "squadEliminated" | "matchStateEnd" => {
                let placement = opt_num(inner, "/placement").unwrap_or(0);
                let won = opt_bool(inner, "/won").unwrap_or(placement == 1);
                if won {
                    self.combat.in_match = false;
                    self.combat.seq = self.combat.seq.wrapping_add(1);
                    out.push(EmittedEvent {
                        kind: "player.mvp".into(),
                        confidence: Confidence::Confirmed,
                        dedup_key: Some(format!("apex_champ:{}", self.combat.seq)),
                        data: json!({
                            "champion": true,
                            "total_kills": self.combat.total_kills,
                            "by_local": true,
                        }),
                    });
                    out.push(EmittedEvent {
                        kind: "match.end".into(),
                        confidence: Confidence::Confirmed,
                        dedup_key: None,
                        data: json!({
                            "won": true,
                            "champion": true,
                            "total_kills": self.combat.total_kills,
                        }),
                    });
                }
            }
            _ => {}
        }

        out
    }

    pub fn ingest_line(&mut self, line: &str) -> Vec<EmittedEvent> {
        let trimmed = line.trim();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                return self.ingest_json(&val);
            }
        }
        let mut out = Vec::new();
        let now = Instant::now();

        if self.line_win_re.is_match(trimmed) {
            self.combat.in_match = false;
            self.combat.seq = self.combat.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "player.mvp".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("apex_line_champ:{}", self.combat.seq)),
                data: json!({ "champion": true, "by_local": true, "line": trimmed }),
            });
            out.push(EmittedEvent {
                kind: "match.end".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({ "won": true, "line": trimmed }),
            });
            return out;
        }

        if let Some(caps) = self.line_start_re.captures(trimmed) {
            let raw_map = caps.name("map").map_or("World's Edge", |m| m.as_str());
            let clean_map = Self::normalize_apex_map(raw_map);
            let mode = caps.name("mode").map_or("Ranked Leagues", |m| m.as_str());
            self.combat.reset_match();
            self.combat.in_match = true;
            self.combat.current_map = clean_map.clone();
            self.combat.current_mode = mode.to_string();
            out.push(EmittedEvent {
                kind: "match.start".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({ "map": clean_map, "mode": mode, "line": trimmed }),
            });
            return out;
        }

        if let Some(caps) = self.line_kill_re.captures(trimmed) {
            let weapon = caps.name("weapon").map_or("", |m| m.as_str());
            let hs = caps
                .name("hs")
                .map_or(false, |m| matches!(m.as_str(), "true" | "1"));
            let mut evs = self.combat.record_kill(hs, "log", now);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    if !weapon.is_empty() {
                        obj.insert("weapon".into(), json!(weapon));
                    }
                    obj.insert("line".into(), json!(trimmed));
                }
            }
            out.extend(evs);
            if self.combat.round_kills >= 3 && !self.combat.clutch_emitted {
                self.combat.clutch_emitted = true;
                self.combat.seq = self.combat.seq.wrapping_add(1);
                out.push(EmittedEvent {
                    kind: "player.squad_wipe".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: Some(format!("apex_line_wipe:{}", self.combat.seq)),
                    data: json!({ "squad_wipe": true, "count": self.combat.round_kills, "by_local": true }),
                });
            }
            return out;
        }

        if let Some(caps) = self.line_down_re.captures(trimmed) {
            let weapon = caps.name("weapon").map_or("", |m| m.as_str());
            let mut evs = self.combat.record_knockdown("log", now);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    obj.insert("knockdown".into(), json!(true));
                    if !weapon.is_empty() {
                        obj.insert("weapon".into(), json!(weapon));
                    }
                    obj.insert("line".into(), json!(trimmed));
                }
            }
            out.extend(evs);
            return out;
        }

        if let Some(hit) = match_combat_fallback_chain("apex", trimmed, false, false) {
            match hit.kind {
                FallbackCombatKind::Death => out.push(self.combat.record_death("log_fallback")),
                FallbackCombatKind::Kill => out.extend(self.combat.record_kill(false, "log_fallback", now)),
            }
            return out;
        }

        out
    }
}

trait StringFallbackExt {
    fn or_else_non_empty<F: FnOnce() -> String>(self, f: F) -> String;
}

impl StringFallbackExt for String {
    fn or_else_non_empty<F: FnOnce() -> String>(self, f: F) -> String {
        if self.trim().is_empty() {
            f()
        } else {
            self
        }
    }
}

pub struct RainbowSixTracker {
    pub(crate) combat: CombatHighlightTracker,
    pub(crate) active_match_folder: String,
    pub(crate) seen_round_files: Vec<String>,
    pub(crate) operator: String,
    match_re: Regex,
    round_start_re: Regex,
    round_end_re: Regex,
    kill_re: Regex,
    headshot_re: Regex,
    plant_re: Regex,
    defuse_re: Regex,
    clutch_re: Regex,
    ace_re: Regex,
    rec_round_re: Regex,
}

impl Default for RainbowSixTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl RainbowSixTracker {
    pub fn new() -> Self {
        Self {
            combat: CombatHighlightTracker::for_game("rainbow_six_siege"),
            active_match_folder: String::new(),
            seen_round_files: Vec::new(),
            operator: String::new(),
            match_re: compile_re(
                r"(?i)(?:MATCH_START|LoadingMap|MapLoaded).*?(?:map[=:\s]+(?P<map>[A-Za-z0-9_ -]+))?(?:.*?mode[=:\s]+(?P<mode>[A-Za-z0-9_ -]+))?",
            ),
            round_start_re: compile_re(
                r"(?i)(?:ROUND_START|ActionPhaseStart|PrepPhaseStart)(?:.*?round[=:\s]+(?P<round>[0-9]+))?(?:.*?operator[=:\s]+(?P<op>[A-Za-z0-9_]+))?",
            ),
            round_end_re: compile_re(
                r"(?i)(?:ROUND_END|RoundCompleted|RoundWon|RoundLost)(?:.*?round[=:\s]+(?P<round>[0-9]+))?(?:.*?(?:won|result)[=:\s]+(?P<won>true|false|1|0|win|loss))?",
            ),
            kill_re: compile_re(
                r"(?i)(?:LocalPlayerKill|EnemyKilled|ConfirmKill|OperatorEliminated|InjureKill|\bKILL\b|\bELIMINATED\b|\bPLAYER_KILL\b)(?:.*?weapon[=:\s]+(?P<weapon>[A-Za-z0-9_-]+))?",
            ),
            headshot_re: compile_re(
                r"(?i)(?:HEADSHOT|HeadshotBonus|HeadshotKill)(?:.*?weapon[=:\s]+(?P<weapon>[A-Za-z0-9_-]+))?",
            ),
            plant_re: compile_re(
                r"(?i)(?:DEFUSER_PLANTED|BombPlanted|PlantedDefuser)",
            ),
            defuse_re: compile_re(
                r"(?i)(?:DEFUSER_DISABLED|BombDefused|DisabledDefuser)",
            ),
            clutch_re: compile_re(
                r"(?i)(?:CLUTCH|OneVsManyWin|ClutchRoundWin)",
            ),
            ace_re: compile_re(
                r"(?i)(?:\bACE\b|TeamWipe5K)",
            ),
            rec_round_re: compile_re(r"(?i)-R(?P<round>[0-9]{1,2})\.rec$"),
        }
    }

    fn extract_header_hint(header_bytes: &[u8]) -> (Option<String>, Option<String>) {
        let lossy = String::from_utf8_lossy(header_bytes).to_lowercase();
        let known_maps = [
            ("oregon", "Oregon"),
            ("clubhouse", "Clubhouse"),
            ("coastline", "Coastline"),
            ("kafe", "Kafe Dostoyevsky"),
            ("chalet", "Chalet"),
            ("bank", "Bank"),
            ("border", "Border"),
            ("consulate", "Consulate"),
            ("villa", "Villa"),
            ("nighthaven", "Nighthaven Labs"),
            ("lair", "Lair"),
            ("emerald", "Emerald Plains"),
            ("kanal", "Kanal"),
            ("outback", "Outback"),
            ("skyscraper", "Skyscraper"),
            ("themepark", "Theme Park"),
        ];
        let known_ops = [
            "ash", "jager", "doc", "bandit", "thermite", "twitch", "smoke", "mute", "hibana",
            "ace", "azami", "fenrir", "deimos", "buck", "valkyrie", "lesion", "sledge",
        ];
        let found_map = known_maps
            .iter()
            .find(|(k, _)| lossy.contains(k))
            .map(|(_, v)| (*v).to_string());
        let found_op = known_ops
            .iter()
            .find(|k| lossy.contains(*k))
            .map(|v| {
                let mut c = v.chars();
                match c.next() {
                    Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                    None => String::new(),
                }
            });
        (found_map, found_op)
    }

    pub fn ingest_replay_round(
        &mut self,
        match_folder_name: &str,
        rec_file_name: &str,
        header_bytes: &[u8],
    ) -> Vec<EmittedEvent> {
        let mut out = Vec::new();
        let (hint_map, hint_op) = Self::extract_header_hint(header_bytes);

        if let Some(ref m) = hint_map {
            self.combat.current_map = m.clone();
        }
        if let Some(ref op) = hint_op {
            self.operator = op.clone();
        }

        if match_folder_name != self.active_match_folder && !match_folder_name.is_empty() {
            self.active_match_folder = match_folder_name.to_string();
            self.seen_round_files.clear();
            self.combat.reset_match();
            self.combat.in_match = true;
            if self.combat.current_mode.is_empty() {
                self.combat.current_mode = "Bomb".into();
            }
            out.push(EmittedEvent {
                kind: "match.start".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("r6_match:{match_folder_name}")),
                data: json!({
                    "match_folder": match_folder_name,
                    "map": self.combat.current_map,
                    "mode": self.combat.current_mode,
                    "operator": self.operator,
                }),
            });
        }

        if !rec_file_name.is_empty()
            && !self
                .seen_round_files
                .iter()
                .any(|f| f.eq_ignore_ascii_case(rec_file_name))
        {
            self.seen_round_files.push(rec_file_name.to_string());
            let round_num = self
                .rec_round_re
                .captures(rec_file_name)
                .and_then(|c| c.name("round"))
                .and_then(|m| m.as_str().parse::<u32>().ok())
                .unwrap_or(self.seen_round_files.len() as u32);

            if round_num > 1 && self.combat.round_kills > 0 {
                let prev_r = (round_num - 1).to_string();
                out.extend(self.combat.record_round_end(Some(&prev_r), None));
            }

            self.combat.current_round = round_num;
            self.combat.reset_round();

            out.push(EmittedEvent {
                kind: "presence.update".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "map": self.combat.current_map,
                    "mode": self.combat.current_mode,
                    "hero": self.operator,
                    "rounds_played": round_num,
                }),
            });
            out.push(EmittedEvent {
                kind: "round.start".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("r6_round:{match_folder_name}:{round_num}")),
                data: json!({
                    "round": round_num,
                    "map": self.combat.current_map,
                    "operator": self.operator,
                    "file": rec_file_name,
                }),
            });
        }

        out
    }

    pub fn ingest_line(&mut self, line: &str) -> Vec<EmittedEvent> {
        let mut out = Vec::new();
        let now = Instant::now();

        if let Some(caps) = self.match_re.captures(line) {
            let map = caps.name("map").map_or("Oregon", |m| m.as_str().trim());
            let mode = caps.name("mode").map_or("Ranked Bomb", |m| m.as_str().trim());
            self.combat.reset_match();
            self.combat.in_match = true;
            self.combat.current_map = map.to_string();
            self.combat.current_mode = mode.to_string();
            out.push(EmittedEvent {
                kind: "presence.update".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({ "map": map, "mode": mode }),
            });
            out.push(EmittedEvent {
                kind: "match.start".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({ "map": map, "mode": mode, "line": line }),
            });
            return out;
        }

        if let Some(caps) = self.round_start_re.captures(line) {
            if let Some(r) = caps.name("round").and_then(|m| m.as_str().parse::<u32>().ok()) {
                self.combat.current_round = r;
            }
            if let Some(op) = caps.name("op").map(|m| m.as_str().trim()) {
                if !op.is_empty() {
                    self.operator = op.to_string();
                }
            }
            self.combat.reset_round();
            out.push(EmittedEvent {
                kind: "round.start".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "round": self.combat.current_round,
                    "operator": self.operator,
                    "line": line,
                }),
            });
            return out;
        }

        if let Some(caps) = self.round_end_re.captures(line) {
            let r_str = caps.name("round").map(|m| m.as_str());
            let won = caps.name("won").map(|m| {
                matches!(m.as_str().to_lowercase().as_str(), "true" | "1" | "win")
            });
            out.extend(self.combat.record_round_end(r_str, won));
            return out;
        }

        if self.plant_re.is_match(line) {
            self.combat.seq = self.combat.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "bomb.planted".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("r6_plant:{}", self.combat.seq)),
                data: json!({ "round": self.combat.current_round, "by_local": true, "line": line }),
            });
            return out;
        }

        if self.defuse_re.is_match(line) {
            self.combat.seq = self.combat.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "bomb.defused".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("r6_defuse:{}", self.combat.seq)),
                data: json!({ "round": self.combat.current_round, "by_local": true, "line": line }),
            });
            return out;
        }

        if self.ace_re.is_match(line) {
            let count = self.combat.round_kills.max(5);
            out.push(self.combat.emit_ace(
                count,
                "r6_ace",
                json!({
                    "round": self.combat.current_round,
                    "round_kills": count,
                    "line": line,
                }),
            ));
            return out;
        }

        if self.clutch_re.is_match(line) {
            if self.combat.round_kills >= 2 && !self.combat.died_in_round {
                let count = self.combat.round_kills;
                out.push(self.combat.emit_clutch(
                    count,
                    "r6_clutch",
                    json!({
                        "round": self.combat.current_round,
                        "round_kills": count,
                        "won": true,
                        "verified_clutch": true,
                        "alive_teammates": 0,
                        "line": line,
                    }),
                ));
            }
            return out;
        }

        if let Some(caps) = self.headshot_re.captures(line) {
            let weapon = caps.name("weapon").map_or("", |m| m.as_str());
            let mut evs = self.combat.record_kill(true, "log", now);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    if !weapon.is_empty() {
                        obj.insert("weapon".into(), json!(weapon));
                    }
                    obj.insert("line".into(), json!(line));
                }
            }
            out.extend(evs);
            return out;
        }

        if let Some(caps) = (!is_non_local_or_noise_combat_line(line)).then(|| self.kill_re.captures(line)).flatten() {
            let weapon = caps.name("weapon").map_or("", |m| m.as_str());
            let mut evs = self.combat.record_kill(false, "log", now);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    if !weapon.is_empty() {
                        obj.insert("weapon".into(), json!(weapon));
                    }
                    obj.insert("line".into(), json!(line));
                }
            }
            out.extend(evs);
            return out;
        }

        if let Some(hit) = match_combat_fallback_chain("rainbow_six", line, false, false) {
            match hit.kind {
                FallbackCombatKind::Death => out.push(self.combat.record_death("log_fallback")),
                FallbackCombatKind::Kill => out.extend(self.combat.record_kill(false, "log_fallback", now)),
            }
            return out;
        }

        out
    }
}

pub struct TheFinalsTracker {
    pub(crate) combat: CombatHighlightTracker,
    state_re: Regex,
    map_re: Regex,
    elim_re: Regex,
    headshot_re: Regex,
    wipe_re: Regex,
    cashout_re: Regex,
    win_re: Regex,
}

impl Default for TheFinalsTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl TheFinalsTracker {
    pub fn new() -> Self {
        Self {
            combat: CombatHighlightTracker::for_game("the_finals"),
            state_re: compile_re(
                r"(?i)(?:LogGameState:\s*Match State Changed from (?P<from>[A-Za-z0-9_]+) to (?P<to>[A-Za-z0-9_]+)|MATCH_START|TournamentRoundStart)",
            ),
            map_re: compile_re(
                r"(?i)(?:LoadMap:\s*|MapName[=:\s]+|Arena[=:\s]+)(?:[A-Za-z0-9_/-]+/)?(?P<map>Monaco|Seoul|Skyway_?Stadium|Las_?Vegas|SYS\$?HORIZON|SYS_?HORIZON|Kyoto|Fortune_?Stadium|Bernal)",
            ),
            elim_re: compile_re(
                r"(?i)(?:PlayerEliminated|EnemyEliminated|CoinScatter|ConfirmKill|KillEvent|HeadshotElimination)",
            ),
            headshot_re: compile_re(
                r"(?i)(?:HeadshotElimination|CriticalKill|Headshot)",
            ),
            wipe_re: compile_re(
                r"(?i)(?:TeamWipe|EnemyTeamWiped|SquadWipe)",
            ),
            cashout_re: compile_re(
                r"(?i)(?:CashoutStolen|CashoutCompleted|VaultOpened|ObjectiveCaptured)",
            ),
            win_re: compile_re(
                r"(?i)(?:TournamentWon|MatchWinner|QualifiedForNextRound|TheFinalsWinner)",
            ),
        }
    }

    pub fn ingest_line(&mut self, line: &str) -> Vec<EmittedEvent> {
        let mut out = Vec::new();
        let now = Instant::now();

        if let Some(caps) = self.map_re.captures(line) {
            let map = caps.name("map").map_or("Monaco", |m| m.as_str());
            if !map.to_lowercase().contains("frontend") && !map.to_lowercase().contains("lobby") {
                self.combat.current_map = map.replace('_', " ");
                out.push(EmittedEvent {
                    kind: "presence.update".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: None,
                    data: json!({
                        "map": self.combat.current_map,
                        "mode": if self.combat.current_mode.is_empty() { "Cashout" } else { &self.combat.current_mode },
                    }),
                });
            }
        }

        if let Some(caps) = self.state_re.captures(line) {
            let to = caps.name("to").map_or("InProgress", |m| m.as_str());
            if to == "InProgress" || line.to_uppercase().contains("MATCH_START") {
                self.combat.reset_match();
                self.combat.in_match = true;
                if self.combat.current_map.is_empty() {
                    self.combat.current_map = "Monaco".into();
                }
                if self.combat.current_mode.is_empty() {
                    self.combat.current_mode = "Cashout".into();
                }
                out.push(EmittedEvent {
                    kind: "match.start".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: None,
                    data: json!({
                        "map": self.combat.current_map,
                        "mode": self.combat.current_mode,
                        "line": line,
                    }),
                });
                return out;
            } else if matches!(to, "WaitingPostMatch" | "LeavingMap" | "Aborted") {
                self.combat.in_match = false;
                out.push(EmittedEvent {
                    kind: "match.end".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: None,
                    data: json!({ "line": line }),
                });
                return out;
            }
        }

        if self.win_re.is_match(line) {
            self.combat.seq = self.combat.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "player.mvp".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("finals_win:{}", self.combat.seq)),
                data: json!({ "won": true, "by_local": true, "line": line }),
            });
            out.push(EmittedEvent {
                kind: "match.end".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({ "won": true, "line": line }),
            });
            return out;
        }

        if self.cashout_re.is_match(line) {
            self.combat.seq = self.combat.seq.wrapping_add(1);
            let is_steal = line.to_lowercase().contains("stolen");
            out.push(EmittedEvent {
                kind: "objective.secured".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("finals_obj:{}", self.combat.seq)),
                data: json!({ "cashout_stolen": is_steal, "by_local": true, "line": line }),
            });
            return out;
        }

        if self.wipe_re.is_match(line) {
            if self.combat.round_kills >= 2 {
                self.combat.seq = self.combat.seq.wrapping_add(1);
                out.push(EmittedEvent {
                    kind: "player.squad_wipe".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: Some(format!("finals_wipe:{}", self.combat.seq)),
                    data: json!({
                        "squad_wipe": true,
                        "count": self.combat.round_kills,
                        "by_local": true,
                        "line": line,
                    }),
                });
            }
            return out;
        }

        if self.headshot_re.is_match(line) {
            out.extend(self.combat.record_kill(true, "log", now));
            return out;
        }

        if self.elim_re.is_match(line) {
            out.extend(self.combat.record_kill(false, "log", now));
            return out;
        }

        if let Some(hit) = match_combat_fallback_chain("the_finals", line, false, false) {
            match hit.kind {
                FallbackCombatKind::Death => out.push(self.combat.record_death("log_fallback")),
                FallbackCombatKind::Kill => out.extend(self.combat.record_kill(false, "log_fallback", now)),
            }
            return out;
        }

        out
    }
}

pub struct ArcRaidersTracker {
    pub(crate) combat: CombatHighlightTracker,
    raid_start_re: Regex,
    kill_re: Regex,
    downed_re: Regex,
    arc_destroyed_re: Regex,
    boss_arc_re: Regex,
    extract_re: Regex,
}

impl Default for ArcRaidersTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ArcRaidersTracker {
    pub fn new() -> Self {
        Self {
            combat: CombatHighlightTracker::for_game("arc_raiders"),
            raid_start_re: compile_re(
                r"(?i)(?:LogGameState:\s*Match State Changed.*to InProgress|RaidStarted|DeployedToZone)(?:[^\r\n]*?\b(?:zone|map)[=:\s]+(?P<map>[A-Za-z0-9_ -]+))?",
            ),
            kill_re: compile_re(
                r"(?i)(?:RaiderEliminated|EnemyRaiderKilled|ConfirmKill|PlayerKill)",
            ),
            downed_re: compile_re(r"(?i)RaiderDowned"),
            arc_destroyed_re: compile_re(r"(?i)ArcDestroyed"),
            boss_arc_re: compile_re(
                r"(?i)(?:BaronDestroyed|QueenDestroyed|BisonDestroyed|HarvesterSecured|VaultExtracted)",
            ),
            extract_re: compile_re(
                r"(?i)(?:ExtractionSuccessful|SafeExtraction|ReturnedToSperanza|RaidExtracted)",
            ),
        }
    }

    pub fn ingest_line(&mut self, line: &str) -> Vec<EmittedEvent> {
        let mut out = Vec::new();
        let now = Instant::now();

        if let Some(caps) = self.raid_start_re.captures(line) {
            let map = caps
                .name("map")
                .map(|m| m.as_str().trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("Buried City");
            self.combat.reset_match();
            self.combat.in_match = true;
            self.combat.current_map = map.replace('_', " ");
            self.combat.current_mode = "Extraction Raid".into();
            out.push(EmittedEvent {
                kind: "presence.update".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "map": self.combat.current_map,
                    "mode": "Extraction Raid",
                }),
            });
            out.push(EmittedEvent {
                kind: "match.start".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "map": self.combat.current_map,
                    "mode": "Extraction Raid",
                    "line": line,
                }),
            });
            return out;
        }

        if self.extract_re.is_match(line) {
            self.combat.in_match = false;
            self.combat.seq = self.combat.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "objective.secured".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("arc_extract:{}", self.combat.seq)),
                data: json!({
                    "extracted": true,
                    "total_kills": self.combat.total_kills,
                    "by_local": true,
                    "line": line,
                }),
            });
            out.push(EmittedEvent {
                kind: "match.end".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "won": true,
                    "extracted": true,
                    "line": line,
                }),
            });
            return out;
        }

        if self.boss_arc_re.is_match(line) {
            self.combat.seq = self.combat.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "objective.secured".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("arc_boss:{}", self.combat.seq)),
                data: json!({ "boss_takedown": true, "by_local": true, "line": line }),
            });
            return out;
        }

        if self.downed_re.is_match(line) {
            out.extend(self.combat.record_knockdown("log", now));
            return out;
        }

        if self.arc_destroyed_re.is_match(line) {
            self.combat.seq = self.combat.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "arc.destroyed".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("arc_destroyed:{}", self.combat.seq)),
                data: json!({ "npc": true, "by_local": true, "line": line }),
            });
            return out;
        }

        if self.kill_re.is_match(line) {
            out.extend(self.combat.record_kill(false, "log", now));
            return out;
        }

        if let Some(hit) = match_combat_fallback_chain("arc_raiders", line, false, false) {
            match hit.kind {
                FallbackCombatKind::Death => out.push(self.combat.record_death("log_fallback")),
                FallbackCombatKind::Kill => out.extend(self.combat.record_kill(false, "log_fallback", now)),
            }
            return out;
        }

        out
    }
}

pub struct MarvelRivalsTracker {
    pub(crate) combat: CombatHighlightTracker,
    pub(crate) hero: String,
    match_start_re: Regex,
    hero_re: Regex,
    ko_re: Regex,
    headshot_re: Regex,
    multiko_re: Regex,
    mvp_re: Regex,
    match_end_re: Regex,
}

impl Default for MarvelRivalsTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl MarvelRivalsTracker {
    pub fn new() -> Self {
        Self {
            combat: CombatHighlightTracker::for_game("marvel_rivals"),
            hero: String::new(),
            match_start_re: compile_re(
                r"(?i)(?:LogGameState:\s*Match State Changed.*to InProgress|MatchStart)(?:[^\r\n]*?\bmap[=:\s]+(?P<map>[A-Za-z0-9_]+(?:\s+[0-9]{4})?))?(?:[^\r\n]*?\bmode[=:\s]+(?P<mode>[A-Za-z0-9_ -]+))?",
            ),
            hero_re: compile_re(
                r"(?i)(?:HeroSelected|CharacterSelected|SelectHero)[=:\s]+(?P<hero>[A-Za-z0-9_ -]+)",
            ),
            ko_re: compile_re(
                r"(?i)(?:PlayerKO|FinalHit|EnemyEliminated|ConfirmKO|LocalPlayerKill)(?:.*?hero[=:\s]+(?P<hero>[A-Za-z0-9_ -]+))?",
            ),
            headshot_re: compile_re(
                r"(?i)(?:HeadshotKO|CriticalKO|HeadshotKill)",
            ),
            multiko_re: compile_re(
                r"(?i)(?P<tier>DoubleKO|TripleKO|QuadraKO|PentaKO|HexaKO|TeamWipe)",
            ),
            mvp_re: compile_re(
                r"(?i)(?:MatchMVP|MatchSVP|AwardedMVP)",
            ),
            match_end_re: compile_re(
                r"(?i)(?:MatchEnd|GameOver|MatchComplete)(?:.*?won[=:\s]+(?P<won>true|false|1|0))?",
            ),
        }
    }

    pub fn ingest_line(&mut self, line: &str) -> Vec<EmittedEvent> {
        let mut out = Vec::new();
        let now = Instant::now();

        if let Some(caps) = self.hero_re.captures(line) {
            let h = caps.name("hero").map_or("", |m| m.as_str().trim());
            if !h.is_empty() {
                self.hero = h.to_string();
                out.push(EmittedEvent {
                    kind: "presence.update".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: None,
                    data: json!({
                        "hero": self.hero,
                        "map": self.combat.current_map,
                        "mode": self.combat.current_mode,
                    }),
                });
            }
            return out;
        }

        if let Some(caps) = self.match_start_re.captures(line) {
            let map = caps
                .name("map")
                .map(|m| m.as_str().trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("");
            let mode = caps
                .name("mode")
                .map(|m| m.as_str().trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("");
            self.combat.reset_match();
            self.combat.in_match = true;
            self.combat.current_map = map.to_string();
            self.combat.current_mode = mode.to_string();
            out.push(EmittedEvent {
                kind: "presence.update".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "map": map,
                    "mode": mode,
                    "hero": self.hero,
                }),
            });
            out.push(EmittedEvent {
                kind: "match.start".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "map": map,
                    "mode": mode,
                    "hero": self.hero,
                    "line": line,
                }),
            });
            return out;
        }

        if self.mvp_re.is_match(line) {
            self.combat.seq = self.combat.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "player.mvp".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("mr_mvp:{}", self.combat.seq)),
                data: json!({
                    "hero": self.hero,
                    "total_kills": self.combat.total_kills,
                    "by_local": true,
                    "line": line,
                }),
            });
            return out;
        }

        if let Some(caps) = self.multiko_re.captures(line) {
            let tier = caps.name("tier").map_or("", |m| m.as_str()).to_lowercase();
            let count = match tier.as_str() {
                "doubleko" => 2,
                "tripleko" => 3,
                "quadrako" => 4,
                "pentako" => 5,
                "hexako" | "teamwipe" => 6,
                _ => 2,
            };
            out.push(self.combat.emit_multikill(
                count,
                "mr_mko",
                json!({
                    "count": count,
                    "hero": self.hero,
                    "tier": tier,
                    "line": line,
                }),
            ));
            if count >= 5 && !self.combat.ace_emitted {
                out.push(self.combat.emit_ace(
                    count,
                    "mr_ace",
                    json!({
                        "count": count,
                        "hero": self.hero,
                        "line": line,
                    }),
                ));
            }
            return out;
        }

        if self.headshot_re.is_match(line) {
            let mut evs = self.combat.record_kill(true, "log", now);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    if !self.hero.is_empty() {
                        obj.insert("hero".into(), json!(self.hero));
                    }
                    obj.insert("line".into(), json!(line));
                }
            }
            out.extend(evs);
            return out;
        }

        if let Some(caps) = self.ko_re.captures(line) {
            if let Some(h) = caps.name("hero").map(|m| m.as_str().trim()) {
                if !h.is_empty() {
                    self.hero = h.to_string();
                }
            }
            let mut evs = self.combat.record_kill(false, "log", now);
            for ev in &mut evs {
                if let Some(obj) = ev.data.as_object_mut() {
                    if !self.hero.is_empty() {
                        obj.insert("hero".into(), json!(self.hero));
                    }
                    obj.insert("line".into(), json!(line));
                }
            }
            out.extend(evs);
            return out;
        }

        if let Some(caps) = self.match_end_re.captures(line) {
            self.combat.in_match = false;
            let won = caps.name("won").map(|m| matches!(m.as_str(), "true" | "1"));
            out.push(EmittedEvent {
                kind: "match.end".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "won": won,
                    "hero": self.hero,
                    "total_kills": self.combat.total_kills,
                    "line": line,
                }),
            });
            return out;
        }

        if let Some(hit) = match_combat_fallback_chain("marvel_rivals", line, false, false) {
            match hit.kind {
                FallbackCombatKind::Death => out.push(self.combat.record_death("log_fallback")),
                FallbackCombatKind::Kill => out.extend(self.combat.record_kill(false, "log_fallback", now)),
            }
            return out;
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r6_clutch_requires_two_kills_and_survival() {
        let mut r6 = RainbowSixTracker::new();
        let _ = r6.ingest_replay_round(
            "Match-2026-12-01_10-00-00-01",
            "Match-2026-12-01_10-00-00-01-R01.rec",
            b"R6Replay Club Ash",
        );
        let _ = r6.ingest_line("KILL weapon=R4-C");
        let one_kill_win = r6.ingest_line("ROUND_END round=1 won=true");
        assert!(!one_kill_win.iter().any(|e| e.kind == "player.clutch"));

        let _ = r6.ingest_replay_round(
            "Match-2026-12-01_10-00-00-01",
            "Match-2026-12-01_10-00-00-01-R02.rec",
            b"R6Replay Club Ash",
        );
        r6.combat.last_kill_at = None;
        let _ = r6.ingest_line("KILL weapon=R4-C");
        r6.combat.last_kill_at = None;
        let _ = r6.ingest_line("KILL weapon=R4-C");
        let _ = r6.combat.record_death("test");
        let dead_win = r6.ingest_line("ROUND_END round=2 won=true");
        assert!(!dead_win.iter().any(|e| e.kind == "player.clutch"));

        let _ = r6.ingest_replay_round(
            "Match-2026-12-01_10-00-00-01",
            "Match-2026-12-01_10-00-00-01-R03.rec",
            b"R6Replay Club Ash",
        );
        r6.combat.last_kill_at = None;
        let _ = r6.ingest_line("KILL weapon=R4-C");
        r6.combat.last_kill_at = None;
        let _ = r6.ingest_line("KILL weapon=R4-C");
        let alive_win = r6.ingest_line("ROUND_END round=3 won=true");
        let clutch = alive_win.iter().find(|e| e.kind == "player.clutch").unwrap();
        assert_eq!(clutch.data["verified_clutch"], json!(true));
    }

    #[test]
    fn non_clutch_verified_shooters_do_not_fake_clutch() {
        let mut cod = CallOfDutyTracker::new();
        assert!(!cod.ingest_line("WarzoneVictory").iter().any(|e| e.kind == "player.clutch"));

        let mut fn_t = FortniteTracker::new();
        assert!(!fn_t.ingest_line("LogAthena: AthenaMatchReport PlayVictoryRoyale Placement: 1").iter().any(|e| e.kind == "player.clutch"));

        let mut tf = TheFinalsTracker::new();
        assert!(!tf.ingest_line("CashoutStolen").iter().any(|e| e.kind == "player.clutch"));

        let mut arc = ArcRaidersTracker::new();
        assert!(!arc.ingest_line("ExtractionSuccessful").iter().any(|e| e.kind == "player.clutch"));

        let mut apex = ApexTracker::new();
        let apex_win = apex.ingest_json(&json!({ "category": "squadEliminated", "placement": 1, "won": true }));
        assert!(!apex_win.iter().any(|e| e.kind == "player.clutch"));
    }
}


