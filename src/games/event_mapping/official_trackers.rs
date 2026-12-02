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

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Local {
    pub(crate) player_name: String,
    pub(crate) steam_id: String,
    pub(crate) team: String,
    pub(crate) health: Option<i64>,
    pub(crate) flashed: Option<i64>,
    pub(crate) round_kills: Option<i64>,
    pub(crate) round_hs: Option<i64>,
    pub(crate) round_dmg: Option<i64>,
    pub(crate) kills: Option<i64>,
    pub(crate) deaths: Option<i64>,
    pub(crate) assists: Option<i64>,
    pub(crate) mvps: Option<i64>,
    pub(crate) score: Option<i64>,
    pub(crate) weapon: Option<String>,
}

#[derive(Clone, Default)]
pub(crate) struct Snap {
    pub(crate) map: String,
    pub(crate) mode: String,
    pub(crate) map_phase: String,
    pub(crate) rounds_played: Option<i64>,
    pub(crate) ct: Option<i64>,
    pub(crate) t: Option<i64>,
    pub(crate) round_phase: String,
    pub(crate) bomb: String,
    pub(crate) win_team: String,
    pub(crate) local: Option<Local>,
    pub(crate) alive_teammates_other: Option<u32>,
}

pub(crate) fn text(v: &Value, p: &str) -> String {
    v.pointer(p)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

pub(crate) fn opt_num(v: &Value, p: &str) -> Option<i64> {
    v.pointer(p).and_then(Value::as_i64)
}

pub(crate) fn opt_f64(v: &Value, p: &str) -> Option<f64> {
    v.pointer(p).and_then(Value::as_f64)
}

pub(crate) fn opt_bool(v: &Value, p: &str) -> Option<bool> {
    match v.pointer(p)? {
        Value::Bool(b) => Some(*b),
        Value::String(s) if s.eq_ignore_ascii_case("true") => Some(true),
        Value::String(s) if s.eq_ignore_ascii_case("false") => Some(false),
        Value::Number(n) => n.as_i64().map(|i| i != 0),
        _ => None,
    }
}

impl Snap {
    pub(crate) fn from_payload(v: &Value) -> Self {
        let own = text(v, "/provider/steamid");
        let player_id = text(v, "/player/steamid");
        let activity = text(v, "/player/activity");
        let team = text(v, "/player/team");
        let is_local = !own.is_empty()
            && own != "0"
            && own == player_id
            && (activity.is_empty() || activity == "playing")
            && (team.is_empty() || team == "CT" || team == "T")
            && v.pointer("/player/state").is_some();

        let local = is_local.then(|| {
            let weapon = v
                .pointer("/player/weapons")
                .and_then(Value::as_object)
                .and_then(|w| {
                    w.values()
                        .find(|x| x.get("state").and_then(Value::as_str) == Some("active"))
                })
                .and_then(|x| x.get("name").and_then(Value::as_str))
                .map(str::to_owned);

            Local {
                player_name: text(v, "/player/name"),
                steam_id: player_id.clone(),
                team: text(v, "/player/team"),
                health: opt_num(v, "/player/state/health"),
                flashed: opt_num(v, "/player/state/flashed"),
                round_kills: opt_num(v, "/player/state/round_kills"),
                round_hs: opt_num(v, "/player/state/round_killhs"),
                round_dmg: opt_num(v, "/player/state/round_totaldmg"),
                kills: opt_num(v, "/player/match_stats/kills"),
                deaths: opt_num(v, "/player/match_stats/deaths"),
                assists: opt_num(v, "/player/match_stats/assists"),
                mvps: opt_num(v, "/player/match_stats/mvps"),
                score: opt_num(v, "/player/match_stats/score"),
                weapon,
            }
        });

        let alive_teammates_other = if let (Some(ref l), Some(allp)) =
            (&local, v.get("allplayers").and_then(Value::as_object))
        {
            if !allp.is_empty() && (l.team == "CT" || l.team == "T") {
                let mut alive_mates = 0u32;
                for (sid, pv) in allp {
                    if sid == &own {
                        continue;
                    }
                    let pteam = pv.get("team").and_then(Value::as_str).unwrap_or("");
                    let hp = pv
                        .pointer("/state/health")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    if pteam == l.team && hp > 0 {
                        alive_mates = alive_mates.saturating_add(1);
                    }
                }
                Some(alive_mates)
            } else {
                None
            }
        } else {
            None
        };
        Self {
            map: text(v, "/map/name"),
            mode: text(v, "/map/mode"),
            map_phase: text(v, "/map/phase"),
            rounds_played: opt_num(v, "/map/round"),
            ct: opt_num(v, "/map/team_ct/score"),
            t: opt_num(v, "/map/team_t/score"),
            round_phase: text(v, "/round/phase"),
            bomb: text(v, "/round/bomb"),
            win_team: text(v, "/round/win_team"),
            local,
            alive_teammates_other,
        }
    }

    pub(crate) fn match_won(&self) -> Option<bool> {
        let team = &self.local.as_ref()?.team;
        let (ct, t) = (self.ct?, self.t?);
        let (mine, theirs) = match team.as_str() {
            "CT" => (ct, t),
            "T" => (t, ct),
            _ => return None,
        };
        if mine == theirs {
            None
        } else {
            Some(mine > theirs)
        }
    }
}


#[derive(Default)]
pub(crate) struct Tracker {
    prev: Option<Snap>,
    prev_local: Option<Local>,
    ace_emitted_round: Option<i64>,
    clutch_emitted_round: Option<i64>,
    last_multikill_round: Option<(i64, i64)>,
    round_first_kill_ms: Option<u64>,
    last_kill_ms: Option<u64>,
    streak_kills: i64,
    match_seq: u64,
}

impl Tracker {
    fn reset_match_state(&mut self) {
        self.ace_emitted_round = None;
        self.clutch_emitted_round = None;
        self.last_multikill_round = None;
        self.round_first_kill_ms = None;
        self.last_kill_ms = None;
        self.streak_kills = 0;
        self.match_seq = self.match_seq.wrapping_add(1);
        self.prev_local = None;
    }

    fn is_respawn_mode(mode: &str) -> bool {
        matches!(
            mode.trim().to_ascii_lowercase().as_str(),
            "gungameprogressive" | "deathmatch" | "gungametrbomb" | "training" | "custom"
        )
    }

    pub(crate) fn ingest(&mut self, cur: Snap) -> Vec<EmittedEvent> {
        self.ingest_at_ms(cur, now_ms())
    }

    pub(crate) fn ingest_at_ms(&mut self, cur: Snap, cur_ms: u64) -> Vec<EmittedEvent> {
        let mut out: Vec<EmittedEvent> = Vec::new();
        let Some(prev) = self.prev.take() else {
            if !cur.map.is_empty() {
                out.push(EmittedEvent {
                    kind: "match.start".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: Some(format!("start:{}:{}:{}", self.match_seq, cur.map, cur.mode)),
                    data: json!({ "map": cur.map, "mode": cur.mode }),
                });
            }
            self.prev_local = cur.local.clone();
            self.prev = Some(cur);
            return out;
        };

        let mut push =
            |kind: &str, confidence: Confidence, dedup_key: Option<String>, data: Value| {
                out.push(EmittedEvent {
                    kind: kind.to_owned(),
                    confidence,
                    dedup_key,
                    data,
                });
            };

        let map_changed = prev.map != cur.map;
        let match_restarted = !map_changed
            && !cur.map.is_empty()
            && ((prev.map_phase == "gameover" && cur.map_phase != "gameover")
                || (matches!((prev.rounds_played, cur.rounds_played), (Some(pr), Some(cr)) if cr == 0 && pr > 0)
                    && cur.map_phase == "warmup"));

        let stats_dropped = match (&self.prev_local, &cur.local) {
            (Some(p), Some(c)) => {
                matches!((p.kills, c.kills), (Some(pk), Some(ck)) if ck < pk && ck == 0)
                    && matches!((p.deaths, c.deaths), (Some(pd), Some(cd)) if cd < pd && cd == 0)
            }
            _ => false,
        };

        if map_changed || match_restarted || stats_dropped {
            self.reset_match_state();
            if map_changed {
                if !prev.map.is_empty() {
                    push(
                        "match.leave",
                        Confidence::Confirmed,
                        None,
                        json!({ "map": prev.map }),
                    );
                }
                if !cur.map.is_empty() {
                    push(
                        "match.start",
                        Confidence::Confirmed,
                        Some(format!("start:{}:{}:{}", self.match_seq, cur.map, cur.mode)),
                        json!({ "map": cur.map, "mode": cur.mode }),
                    );
                }
            } else {
                push(
                    "match.reset",
                    Confidence::Confirmed,
                    None,
                    json!({ "map": cur.map, "mode": cur.mode }),
                );
            }
            self.prev_local = cur.local.clone();
            self.prev = Some(cur);
            return out;
        }

        if cur.map.is_empty() {
            self.prev = Some(cur);
            return out;
        }

        if prev.map_phase != cur.map_phase && !cur.map_phase.is_empty() {
            push(
                "match.phase",
                Confidence::Confirmed,
                None,
                json!({ "phase": cur.map_phase, "map": cur.map }),
            );
            if cur.map_phase == "gameover" {
                push(
                    "match.end",
                    Confidence::Confirmed,
                    Some(format!("end:{}:{}:{:?}:{:?}", self.match_seq, cur.map, cur.ct, cur.t)),
                    json!({
                        "map": cur.map,
                        "ct": cur.ct,
                        "t": cur.t,
                        "won": cur.match_won(),
                    }),
                );
            }
        }

        let mut pending_round_over: Option<(String, Option<bool>, Value)> = None;
        if !cur.round_phase.is_empty() && prev.round_phase != cur.round_phase {
            if (cur.round_phase == "freezetime" || cur.round_phase == "live")
                && prev.round_phase == "over"
            {
                self.last_multikill_round = None;
                self.clutch_emitted_round = None;
                self.round_first_kill_ms = None;
                self.last_kill_ms = None;
                self.streak_kills = 0;
            }
            let mut data = json!({
                "rounds_played": cur.rounds_played,
                "ct": cur.ct,
                "t": cur.t,
            });
            let mut round_won = None;
            if cur.round_phase == "over" && !cur.win_team.is_empty() {
                data["winner"] = json!(cur.win_team);
                let won = cur
                    .local
                    .as_ref()
                    .filter(|l| l.team == "CT" || l.team == "T")
                    .map(|l| l.team == cur.win_team);
                data["won"] = json!(won);
                round_won = won;
            }
            pending_round_over = Some((format!("round.{}", cur.round_phase), round_won, data));
        }

        let in_warmup_or_nonlive = cur.map_phase.eq_ignore_ascii_case("warmup")
            || cur.map_phase.eq_ignore_ascii_case("intermission");
        if in_warmup_or_nonlive {
            self.round_first_kill_ms = None;
            self.last_kill_ms = None;
            self.streak_kills = 0;
            self.last_multikill_round = None;
            self.clutch_emitted_round = None;
            self.ace_emitted_round = None;
        }

        if !in_warmup_or_nonlive && prev.bomb != cur.bomb && matches!(cur.bomb.as_str(), "planted" | "defused" | "exploded")
        {
            let bomb_data = if cur.bomb == "planted" || cur.bomb == "defused" {
                json!({ "rounds_played": cur.rounds_played, "by_local": true })
            } else {
                json!({ "rounds_played": cur.rounds_played })
            };
            push(
                &format!("bomb.{}", cur.bomb),
                Confidence::Confirmed,
                Some(format!("bomb:{}:{}:{}:{:?}", self.match_seq, cur.map, cur.bomb, cur.rounds_played)),
                bomb_data,
            );
        }

        let map_name = &cur.map;
        let match_seq = self.match_seq;
        let respawn_mode = Self::is_respawn_mode(&cur.mode);
        let cs2_streak_win_ms = combat_timing_profile_for_game("cs2").streak_window_ms.max(25_000);
        if let Some(ref c) = cur.local {
            if !in_warmup_or_nonlive {
                if let Some(ref p) = self.prev_local {
                    let died_this_step = matches!((p.deaths, c.deaths), (Some(pd), Some(cd)) if cd > pd)
                        || matches!((p.health, c.health), (Some(ph), Some(ch)) if ph > 0 && ch == 0);
                    if c.round_kills.unwrap_or(0) < p.round_kills.unwrap_or(0) || died_this_step {
                        self.last_multikill_round = None;
                        if !died_this_step {
                            self.ace_emitted_round = None;
                            self.clutch_emitted_round = None;
                        }
                        self.round_first_kill_ms = None;
                        self.last_kill_ms = None;
                        self.streak_kills = 0;
                    }
                    let round_num = cur.rounds_played.unwrap_or(-1);

                    let match_delta = match (p.kills, c.kills) {
                        (Some(pk), Some(ck)) if ck > pk => ck - pk,
                        _ => 0,
                    };
                    let round_delta = match (p.round_kills, c.round_kills) {
                        (Some(prk), Some(crk)) if crk > prk => crk - prk,
                        (None, Some(crk)) if crk > 0 => crk,
                        _ => 0,
                    };
                    let delta_kills = if respawn_mode && p.kills.is_some() && c.kills.is_some() {
                        match_delta
                    } else {
                        match_delta.max(round_delta)
                    };
                    if delta_kills > 0 {
                        let pk = p.kills.or(p.round_kills).unwrap_or(0);
                        let ck = c.kills.or(c.round_kills).unwrap_or(pk + delta_kills);
                        if let Some(prev_ms) = self.last_kill_ms {
                            if cur_ms.saturating_sub(prev_ms) > cs2_streak_win_ms {
                                self.streak_kills = 0;
                                self.round_first_kill_ms = Some(cur_ms);
                            }
                        }
                        self.streak_kills = self.streak_kills.saturating_add(delta_kills);
                        self.last_kill_ms = Some(cur_ms);
                        if self.round_first_kill_ms.is_none()
                            || (!respawn_mode && c.round_kills.unwrap_or(1) <= 1 && self.streak_kills <= delta_kills)
                            || (respawn_mode && self.streak_kills <= delta_kills)
                        {
                            self.round_first_kill_ms = Some(cur_ms);
                        }
                        let seq_ms = self.round_first_kill_ms.unwrap_or(cur_ms);
                        let effective_rk = if respawn_mode {
                            Some(self.streak_kills)
                        } else {
                            c.round_kills
                        };
                        if delta_kills == 1 {
                            let hs_delta = match (p.round_hs, c.round_hs) {
                                (Some(phs), Some(chs)) if chs >= phs => Some(chs - phs > 0),
                                _ => None,
                            };
                            let active_weapon = c.weapon.as_deref().or(p.weapon.as_deref());
                            let knife = active_weapon
                                .map(|w| w.contains("knife") || w.contains("bayonet"))
                                .unwrap_or(false);
                            push(
                                "player.kill",
                                Confidence::Confirmed,
                                Some(format!("kill:{match_seq}:{map_name}:{ck}")),
                                json!({
                                    "count": 1,
                                    "counter_delta": 1,
                                    "counter_total": ck,
                                    "total": ck,
                                    "round_kills": effective_rk,
                                    "streak_kills": self.streak_kills,
                                    "headshot": hs_delta,
                                    "bodyshot": hs_delta.map(|hs| !hs),
                                    "weapon": active_weapon,
                                    "team": c.team,
                                    "player_name": c.player_name,
                                    "score": c.score,
                                    "round_dmg": c.round_dmg,
                                    "weapon_confidence": if active_weapon.is_some() { "inferred_active_weapon" } else { "unavailable" },
                                    "knife": if active_weapon.is_some() { json!(knife) } else { Value::Null },
                                    "health": c.health,
                                    "flashed": c.flashed.map(|f| f > 0),
                                    "rounds_played": cur.rounds_played,
                                    "by_local": true,
                                    "sequence_start_ms": seq_ms,
                                }),
                            );
                        } else if delta_kills > 1 {
                            let hs_delta = match (p.round_hs, c.round_hs) {
                                (Some(phs), Some(chs)) if chs >= phs => Some(chs - phs),
                                _ => None,
                            };
                            push(
                                "player.kill",
                                Confidence::Confirmed,
                                Some(format!("kill_batch:{match_seq}:{map_name}:{pk}->{ck}")),
                                json!({
                                    "count": delta_kills,
                                    "counter_delta": delta_kills,
                                    "counter_total": ck,
                                    "total": ck,
                                    "previous_total": pk,
                                    "round_kills": effective_rk,
                                    "streak_kills": self.streak_kills,
                                    "headshots_in_batch": hs_delta,
                                    "headshot": Value::Null,
                                    "weapon": Value::Null,
                                    "knife": Value::Null,
                                    "health": c.health,
                                    "rounds_played": cur.rounds_played,
                                    "by_local": true,
                                    "sequence_start_ms": seq_ms,
                                }),
                            );
                        }
                    }

                    if let (Some(pd), Some(cd)) = (p.deaths, c.deaths) {
                        if cd > pd {
                            push(
                                "player.death",
                                Confidence::Confirmed,
                                Some(format!("death:{match_seq}:{map_name}:{cd}")),
                                json!({
                                    "count": cd - pd,
                                    "total": cd,
                                    "rounds_played": cur.rounds_played,
                                }),
                            );
                        }
                    }

                    if let (Some(pa), Some(ca)) = (p.assists, c.assists) {
                        if ca > pa {
                            push(
                                "player.assist",
                                Confidence::Confirmed,
                                Some(format!("assist:{match_seq}:{map_name}:{ca}")),
                                json!({
                                    "count": ca - pa,
                                    "total": ca,
                                    "rounds_played": cur.rounds_played,
                                }),
                            );
                        }
                    }

                    if let (Some(pm), Some(cm)) = (p.mvps, c.mvps) {
                        if cm > pm {
                            push(
                                "player.mvp",
                                Confidence::Confirmed,
                                Some(format!("mvp:{match_seq}:{map_name}:{cm}")),
                                json!({ "total": cm, "rounds_played": cur.rounds_played, "by_local": true }),
                            );
                        }
                    }

                    if let (Some(pf), Some(cf)) = (p.flashed, c.flashed) {
                        if pf == 0 && cf > 0 {
                            push(
                                "player.flashed",
                                Confidence::Confirmed,
                                None,
                                json!({ "amount": cf }),
                            );
                        }
                    }

                    if delta_kills > 0 {
                        let seq_ms = self.round_first_kill_ms.unwrap_or(cur_ms);
                        if respawn_mode {
                            let sk = self.streak_kills;
                            if sk >= 2 {
                                push(
                                    "player.multikill",
                                    Confidence::Confirmed,
                                    Some(format!("mk_streak:{match_seq}:{map_name}:{}:{sk}", c.kills.unwrap_or(sk))),
                                    json!({
                                        "count": sk,
                                        "round_kills": sk,
                                        "streak_kills": sk,
                                        "rounds_played": cur.rounds_played,
                                        "by_local": true,
                                        "sequence_start_ms": seq_ms,
                                    }),
                                );
                            }
                        } else if let Some(crk) = c.round_kills {
                            let prk = p.round_kills.unwrap_or(0);
                            if crk > prk && crk >= 2 && self.streak_kills >= 2 {
                                let already_emitted_same = self
                                    .last_multikill_round
                                    .map_or(false, |(r, k)| r == round_num && k >= crk);
                                if !already_emitted_same {
                                    self.last_multikill_round = Some((round_num, crk));
                                    push(
                                        "player.multikill",
                                        Confidence::Confirmed,
                                        Some(format!("mk:{match_seq}:{map_name}:{round_num}:{crk}")),
                                        json!({
                                            "count": crk,
                                            "round_kills": crk,
                                            "streak_kills": self.streak_kills,
                                            "rounds_played": cur.rounds_played,
                                            "by_local": true,
                                            "sequence_start_ms": seq_ms,
                                        }),
                                    );
                                }
                            }
                            if crk >= 5 && self.ace_emitted_round != Some(round_num) {
                                self.ace_emitted_round = Some(round_num);
                                push(
                                    "player.ace",
                                    Confidence::Confirmed,
                                    Some(format!("ace:{match_seq}:{map_name}:{round_num}")),
                                    json!({
                                        "count": crk,
                                        "rounds_played": cur.rounds_played,
                                        "round_kills": crk,
                                        "by_local": true,
                                        "sequence_start_ms": seq_ms,
                                    }),
                                );
                            }
                        }
                    }
                }
            }
            self.prev_local = Some(c.clone());
        }

        if let Some((round_kind, round_won, data)) = pending_round_over {
            if !in_warmup_or_nonlive && cur.round_phase == "over" && round_won == Some(true) {
                if let Some(ref c) = cur.local {
                    let rk = c.round_kills.unwrap_or(0);
                    let hp = c.health.unwrap_or(100);
                    let round_num = cur.rounds_played.unwrap_or(-1);
                    let seq_ms = self.round_first_kill_ms.unwrap_or(cur_ms);
                    let respawn = Self::is_respawn_mode(&cur.mode);
                    if !respawn && rk >= 3 {
                        push(
                            "player.round_multikill_win",
                            Confidence::Confirmed,
                            Some(format!("rmw:{}:{}:{}", self.match_seq, cur.map, round_num)),
                            json!({
                                "count": rk,
                                "round_kills": rk,
                                "health": c.health,
                                "rounds_played": cur.rounds_played,
                                "won": true,
                                "by_local": true,
                                "sequence_start_ms": seq_ms,
                            }),
                        );
                    }
                    let allplayers_clutch_ok = cur.alive_teammates_other == Some(0);
                    if !respawn
                        && allplayers_clutch_ok
                        && hp > 0
                        && rk >= 2
                        && (rk >= 3 || hp <= 40)
                        && self.clutch_emitted_round != Some(round_num)
                    {
                        self.clutch_emitted_round = Some(round_num);
                        push(
                            "player.clutch",
                            Confidence::Confirmed,
                            Some(format!("clutch:{}:{}:{}", self.match_seq, cur.map, round_num)),
                            json!({
                                "count": rk,
                                "round_kills": rk,
                                "health": c.health,
                                "rounds_played": cur.rounds_played,
                                "won": true,
                                "verified_clutch": true,
                                "alive_teammates": 0,
                                "by_local": true,
                                "sequence_start_ms": seq_ms,
                            }),
                        );
                    }
                }
            }
            push(&round_kind, Confidence::Confirmed, None, data);
        }

        self.prev = Some(cur);
        out
    }
}

#[derive(Default)]
pub(crate) struct DotaTracker {
    prev_map: String,
    prev_state: String,
    prev_kills: Option<i64>,
    prev_deaths: Option<i64>,
    prev_assists: Option<i64>,
    prev_level: Option<i64>,
    prev_win_team: String,
    streak_kills: i64,
    last_kill_clock: Option<f64>,
    streak_first_kill_ms: Option<u64>,
    match_seq: u64,
}

impl DotaTracker {
    pub(crate) fn ingest(&mut self, v: &Value) -> Vec<EmittedEvent> {
        let mut out = Vec::new();
        let map_name = text(v, "/map/name");
        let game_state = text(v, "/map/game_state");
        let win_team = text(v, "/map/win_team");
        let clock_time = v.pointer("/map/clock_time").and_then(Value::as_f64);
        let player_team = text(v, "/player/team_name");

        if map_name != self.prev_map {
            if !self.prev_map.is_empty() {
                out.push(EmittedEvent {
                    kind: "match.leave".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: None,
                    data: json!({ "map": self.prev_map }),
                });
            }
            if !map_name.is_empty() {
                out.push(EmittedEvent {
                    kind: "match.start".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: None,
                    data: json!({ "map": map_name, "state": game_state }),
                });
            }
            self.prev_map = map_name.clone();
            self.prev_kills = None;
            self.prev_deaths = None;
            self.prev_assists = None;
            self.prev_level = None;
            self.prev_win_team.clear();
            self.streak_kills = 0;
            self.last_kill_clock = None;
            self.streak_first_kill_ms = None;
            self.match_seq = self.match_seq.wrapping_add(1);
        }

        if !game_state.is_empty() && game_state != self.prev_state {
            out.push(EmittedEvent {
                kind: "match.phase".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({ "phase": game_state, "clock_time": clock_time }),
            });
            if game_state == "DOTA_GAMERULES_STATE_POST_GAME"
                && !win_team.is_empty()
                && win_team != "none"
            {
                let won =
                    (!player_team.is_empty()).then(|| player_team.eq_ignore_ascii_case(&win_team));
                out.push(EmittedEvent {
                    kind: "match.end".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: Some(format!("dota_end:{}:{map_name}:{win_team}", self.match_seq)),
                    data: json!({ "winner": win_team, "won": won, "clock_time": clock_time }),
                });
                self.prev_win_team = win_team;
            }
            self.prev_state = game_state;
        }

        let provider_sid = text(v, "/provider/steamid");
        let player_sid = text(v, "/player/steamid");
        let is_spectating =
            !provider_sid.is_empty() && !player_sid.is_empty() && provider_sid != player_sid;
        if is_spectating {
            return out;
        }
        let kills = opt_num(v, "/player/kills");
        let deaths = opt_num(v, "/player/deaths");
        let assists = opt_num(v, "/player/assists");
        let level = opt_num(v, "/hero/level");
        let hero_name = text(v, "/hero/name");

        if let (Some(pk), Some(ck)) = (self.prev_kills, kills) {
            if ck > pk {
                let delta = ck - pk;
                let profile = combat_timing_profile_for_game("dota2");
                let max_clock_gap = (profile.streak_window_ms as f64 / 1000.0).max(18.0);
                let within_streak = match (self.last_kill_clock, clock_time) {
                    (Some(prev_c), Some(cur_c)) => (cur_c - prev_c).abs() <= max_clock_gap,
                    _ => delta > 1 || self.streak_kills > 0,
                };
                let cur_ms = now_ms();
                if within_streak {
                    self.streak_kills += delta;
                    if self.streak_first_kill_ms.is_none() {
                        self.streak_first_kill_ms = Some(cur_ms);
                    }
                } else {
                    self.streak_kills = delta;
                    self.streak_first_kill_ms = Some(cur_ms);
                }
                let seq_ms = self.streak_first_kill_ms.unwrap_or(cur_ms);
                self.last_kill_clock = clock_time;

                let mseq = self.match_seq;
                out.push(EmittedEvent {
                    kind: "player.kill".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: Some(format!("dota_kill:{mseq}:{ck}")),
                    data: json!({
                        "count": delta,
                        "total": ck,
                        "hero": hero_name,
                        "by_local": true,
                        "sequence_start_ms": seq_ms,
                        "kill_list": v.pointer("/player/kill_list").cloned().unwrap_or(Value::Null),
                    }),
                });

                if self.streak_kills >= profile.multikill_threshold as i64 {
                    out.push(EmittedEvent {
                        kind: "player.multikill".into(),
                        confidence: Confidence::Confirmed,
                        dedup_key: Some(format!("dota_mk:{mseq}:{ck}:{}", self.streak_kills)),
                        data: json!({
                            "count": self.streak_kills,
                            "total": ck,
                            "hero": hero_name,
                            "by_local": true,
                            "sequence_start_ms": seq_ms,
                        }),
                    });
                }
                if self.streak_kills >= profile.ace_threshold as i64 {
                    out.push(EmittedEvent {
                        kind: "player.ace".into(),
                        confidence: Confidence::Confirmed,
                        dedup_key: Some(format!("dota_rampage:{mseq}:{ck}")),
                        data: json!({
                            "count": self.streak_kills,
                            "total": ck,
                            "hero": hero_name,
                            "rampage": true,
                            "by_local": true,
                            "sequence_start_ms": seq_ms,
                        }),
                    });
                }
            }
        }
        let mseq = self.match_seq;
        if let (Some(pd), Some(cd)) = (self.prev_deaths, deaths) {
            if cd > pd {
                self.streak_kills = 0;
                self.last_kill_clock = None;
                self.streak_first_kill_ms = None;
                out.push(EmittedEvent {
                    kind: "player.death".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: Some(format!("dota_death:{mseq}:{cd}")),
                    data: json!({ "count": cd - pd, "total": cd, "hero": hero_name }),
                });
            }
        }
        if let (Some(pa), Some(ca)) = (self.prev_assists, assists) {
            if ca > pa {
                out.push(EmittedEvent {
                    kind: "player.assist".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: Some(format!("dota_assist:{mseq}:{ca}")),
                    data: json!({ "count": ca - pa, "total": ca, "hero": hero_name }),
                });
            }
        }
        if let (Some(pl), Some(cl)) = (self.prev_level, level) {
            if cl > pl {
                out.push(EmittedEvent {
                    kind: "hero.level_up".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: Some(format!("dota_lvl:{mseq}:{cl}")),
                    data: json!({ "level": cl, "hero": hero_name }),
                });
            }
        }

        self.prev_kills = kills;
        self.prev_deaths = deaths;
        self.prev_assists = assists;
        self.prev_level = level;
        out
    }
}

struct RlPlayerSnap {
    name: String,
    team: Option<i64>,
    score: Option<i64>,
    goals: Option<i64>,
    assists: Option<i64>,
    saves: Option<i64>,
    shots: Option<i64>,
    demolishes: Option<i64>,
    demolished: bool,
    supersonic: bool,
}

#[derive(Default)]
pub(crate) struct RlTracker {
    arena: String,
    overtime: bool,
    has_winner: bool,
    local_name: String,
    local_id: String,
    local_team: Option<i64>,
    players: HashMap<String, RlPlayerSnap>,
    identity_checked: bool,
    cached_local_names: Vec<String>,
}

impl RlTracker {
    pub(crate) fn arena_name(&self) -> &str {
        if self.arena.is_empty() {
            "unknown"
        } else {
            &self.arena
        }
    }

    pub(crate) fn reset(&mut self) {
        self.arena.clear();
        self.overtime = false;
        self.has_winner = false;
        self.local_name.clear();
        self.local_id.clear();
        self.local_team = None;
        self.players.clear();
    }

    pub(crate) fn has_local_identity(&self) -> bool {
        !self.local_name.is_empty() || !self.local_id.is_empty()
    }

    pub(crate) fn is_target_local(&self, target: &Value) -> bool {
        let is_explicit_local = target
            .get("bLocalPlayer")
            .or_else(|| target.get("local"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_explicit_local {
            return true;
        }
        if self.local_name.is_empty() && self.local_id.is_empty() {
            return false;
        }
        let cand_name = target
            .get("Name")
            .or_else(|| target.get("name"))
            .and_then(Value::as_str)
            .or_else(|| target.as_str())
            .unwrap_or("");
        let cand_id = target
            .get("UniqueId")
            .or_else(|| target.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !self.local_id.is_empty() && !cand_id.is_empty() && cand_id == self.local_id {
            return true;
        }
        if !self.local_name.is_empty()
            && !cand_name.is_empty()
            && cand_name.eq_ignore_ascii_case(&self.local_name)
        {
            return true;
        }
        false
    }

    pub(crate) fn ingest_update_state(&mut self, data: &Value) -> Vec<EmittedEvent> {
        let mut out = Vec::new();
        let Some(game) = data.get("Game") else {
            return out;
        };

        if opt_bool(game, "/bReplay").unwrap_or(false) {
            return out;
        }
        let arena = text(game, "/Arena");
        let is_overtime = opt_bool(game, "/bOvertime").unwrap_or(false);
        let has_winner = opt_bool(game, "/bHasWinner").unwrap_or(false);
        let winner = text(game, "/Winner");

        if !arena.is_empty() && arena != self.arena {
            self.arena = arena.clone();
            self.overtime = false;
            self.has_winner = false;
            self.players.clear();
            out.push(EmittedEvent {
                kind: "match.start".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "arena": arena,
                    "teams": game.get("Teams").cloned().unwrap_or(Value::Null),
                }),
            });
        }

        if is_overtime && !self.overtime {
            self.overtime = true;
            out.push(EmittedEvent {
                kind: "match.overtime".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({ "arena": self.arena }),
            });
        }

        if has_winner && !self.has_winner {
            self.has_winner = true;
            out.push(EmittedEvent {
                kind: "match.end".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "arena": self.arena,
                    "winner": winner,
                    "teams": game.get("Teams").cloned().unwrap_or(Value::Null),
                }),
            });
        }

        let local_name = text(data, "/LocalPlayerName")
            .chars()
            .collect::<String>();
        let primary_id = text(data, "/PrimaryPlayer/UniqueId");
        if let Some(players) = data.get("Players").and_then(Value::as_array) {
            let single_player_list = players.len() == 1;
            let any_explicit_local = single_player_list
                || players.iter().any(|p| {
                    let n = text(p, "/Name");
                    let uid = text(p, "/UniqueId");
                    opt_bool(p, "/bLocalPlayer").unwrap_or(false)
                        || (!local_name.is_empty() && n.eq_ignore_ascii_case(&local_name))
                        || (!primary_id.is_empty() && uid == primary_id)
                        || (!self.local_id.is_empty() && !uid.is_empty() && uid == self.local_id)
                        || (!self.local_name.is_empty()
                            && !n.is_empty()
                            && n.eq_ignore_ascii_case(&self.local_name))
                });
            if !any_explicit_local && !self.identity_checked {
                self.identity_checked = true;
                for id_opt in [
                    crate::core::identity::discover_steam_local_identity_sync(),
                    crate::core::identity::discover_epic_local_identity_sync(),
                ] {
                    if let Some(ident) = id_opt {
                        let disp = ident.display_id.trim();
                        if !disp.is_empty() {
                            self.cached_local_names.push(disp.to_string());
                            let base = disp.split('#').next().unwrap_or(disp).trim();
                            if !base.is_empty() && !base.eq_ignore_ascii_case(disp) {
                                self.cached_local_names.push(base.to_string());
                            }
                        }
                        let acc = ident.account_id.trim();
                        if !acc.is_empty() && !acc.starts_with("***") {
                            self.cached_local_names.push(acc.to_string());
                        }
                    }
                }
            }
            for (_p_idx, p) in players.iter().enumerate() {
                let name = text(p, "/Name");
                if name.is_empty() {
                    continue;
                }
                let uid_str = text(p, "/UniqueId");
                let is_bot = opt_bool(p, "/bBot").unwrap_or(false);
                let explicit_local = single_player_list
                    || opt_bool(p, "/bLocalPlayer").unwrap_or(false)
                    || (!local_name.is_empty() && name.eq_ignore_ascii_case(&local_name))
                    || (!primary_id.is_empty() && uid_str == primary_id)
                    || (!self.local_id.is_empty() && !uid_str.is_empty() && uid_str == self.local_id)
                    || (!self.local_name.is_empty() && name.eq_ignore_ascii_case(&self.local_name));
                let fallback_local = !explicit_local
                    && !any_explicit_local
                    && !is_bot
                    && self.cached_local_names.iter().any(|cand| {
                        cand.eq_ignore_ascii_case(&name)
                            || (!uid_str.is_empty() && cand.eq_ignore_ascii_case(&uid_str))
                    });
                let is_local_player = explicit_local || fallback_local;
                let rl_conf = if fallback_local {
                    Confidence::Inferred
                } else {
                    Confidence::Confirmed
                };
                let id_key = if uid_str.is_empty() {
                    name.clone()
                } else {
                    uid_str
                };
                let cur = RlPlayerSnap {
                    name: name.clone(),
                    team: opt_num(p, "/Team"),
                    score: opt_num(p, "/Score"),
                    goals: opt_num(p, "/Goals"),
                    assists: opt_num(p, "/Assists"),
                    saves: opt_num(p, "/Saves"),
                    shots: opt_num(p, "/Shots"),
                    demolishes: opt_num(p, "/Demolishes"),
                    demolished: opt_bool(p, "/bDemolished").unwrap_or(false),
                    supersonic: opt_bool(p, "/bSupersonic").unwrap_or(false),
                };

                if is_local_player {
                    self.local_name = name.clone();
                    self.local_id = id_key.clone();
                    self.local_team = cur.team;
                }
                if let Some(prev) = self.players.get(&id_key) {
                    if is_local_player {
                        if let (Some(pg), Some(cg)) = (prev.goals, cur.goals) {
                            if cg > pg {
                                let arena_key = self.arena_name();
                                out.push(EmittedEvent {
                                    kind: "sport.goal".into(),
                                    confidence: rl_conf,
                                    dedup_key: Some(format!("rl_goal:{}:{}", arena_key, now_ms() / 3_000)),
                                    data: json!({
                                        "player": cur.name,
                                        "team": cur.team,
                                        "goals": cg,
                                        "count": cg - pg,
                                        "by_local": true,
                                        "identity_known": !fallback_local,
                                    }),
                                });
                                if cg >= 3 && pg < 3 {
                                    out.push(EmittedEvent {
                                        kind: "sport.hat_trick".into(),
                                        confidence: Confidence::Confirmed,
                                        dedup_key: Some(format!(
                                            "rl_hat_trick:{}:{id_key}:{cg}",
                                            self.arena
                                        )),
                                        data: json!({
                                            "player": cur.name,
                                            "team": cur.team,
                                            "goals": cg,
                                            "by_local": true,
                                        }),
                                    });
                                }
                                if self.overtime {
                                    out.push(EmittedEvent {
                                        kind: "player.clutch".into(),
                                        confidence: Confidence::Confirmed,
                                        dedup_key: Some(format!(
                                            "rl_ot_clutch:{}:{id_key}:{cg}",
                                            self.arena
                                        )),
                                        data: json!({
                                            "player": cur.name,
                                            "team": cur.team,
                                            "goals": cg,
                                            "overtime": true,
                                            "by_local": true,
                                        }),
                                    });
                                }
                            }
                        }
                        if let (Some(ps), Some(cs)) = (prev.saves, cur.saves) {
                            if cs > ps {
                                out.push(EmittedEvent {
                                    kind: "sport.epic_save".into(),
                                    confidence: Confidence::Confirmed,
                                    dedup_key: Some(format!("rl_save:{}:{id_key}:{cs}", self.arena)),
                                    data: json!({
                                        "player": cur.name,
                                        "team": cur.team,
                                        "saves": cs,
                                        "count": cs - ps,
                                        "by_local": true,
                                    }),
                                });
                            }
                        }
                        if let (Some(pa), Some(ca)) = (prev.assists, cur.assists) {
                            if ca > pa {
                                out.push(EmittedEvent {
                                    kind: "player.assist".into(),
                                    confidence: Confidence::Confirmed,
                                    dedup_key: Some(format!("rl_assist:{}:{id_key}:{ca}", self.arena)),
                                    data: json!({
                                        "player": cur.name,
                                        "team": cur.team,
                                        "assists": ca,
                                        "count": ca - pa,
                                        "by_local": true,
                                    }),
                                });
                            }
                        }
                        if let (Some(pd), Some(cd)) = (prev.demolishes, cur.demolishes) {
                            if cd > pd {
                                out.push(EmittedEvent {
                                    kind: "statfeed.demolish".into(),
                                    confidence: Confidence::Confirmed,
                                    dedup_key: Some(format!("rl_demo:{}:{id_key}:{cd}", self.arena)),
                                    data: json!({
                                        "player": cur.name,
                                        "team": cur.team,
                                        "demolishes": cd,
                                        "count": cd - pd,
                                        "by_local": true,
                                    }),
                                });
                            }
                        }
                    }
                    if !prev.demolished && cur.demolished {
                        out.push(EmittedEvent {
                            kind: "player.demolished".into(),
                            confidence: Confidence::Confirmed,
                            dedup_key: None,
                            data: json!({
                                "player": cur.name,
                                "team": cur.team,
                                "by_local": is_local_player,
                            }),
                        });
                        if is_local_player {
                            out.push(EmittedEvent {
                                kind: "player.death".into(),
                                confidence: Confidence::Confirmed,
                                dedup_key: None,
                                data: json!({
                                    "player": cur.name,
                                    "team": cur.team,
                                    "count": 1,
                                    "by_local": true,
                                }),
                            });
                        }
                    }
                    if !prev.supersonic && cur.supersonic {
                        out.push(EmittedEvent {
                            kind: "player.supersonic".into(),
                            confidence: Confidence::Confirmed,
                            dedup_key: None,
                            data: json!({
                                "player": cur.name,
                                "team": cur.team,
                                "speed": opt_f64(p, "/Speed"),
                                "boost": opt_f64(p, "/Boost").or_else(|| opt_num(p, "/Boost").map(|b| b as f64)),
                            }),
                        });
                    }
                }
                self.players.insert(id_key, cur);
            }
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cs2_payload(map_phase: &str, round_phase: &str, team: &str, rk: i64, k: i64, allplayers: Option<Value>) -> Value {
        let mut v = json!({
            "provider": { "steamid": "100" },
            "map": {
                "name": "de_mirage",
                "mode": "competitive",
                "phase": map_phase,
                "round": 3,
                "team_ct": { "score": 1 },
                "team_t": { "score": 1 }
            },
            "round": { "phase": round_phase, "bomb": "" },
            "player": {
                "steamid": "100",
                "team": team,
                "activity": "playing",
                "state": { "health": 100, "flashed": 0, "round_kills": rk, "round_killhs": 0 },
                "match_stats": { "kills": k, "deaths": 0, "assists": 0, "mvps": 0 }
            }
        });
        if let Some(ap) = allplayers {
            v["allplayers"] = ap;
        }
        v
    }

    #[test]
    fn cs2_warmup_and_spectator_ignore_kills_and_unverified_clutch() {
        let mut t = Tracker::default();
        let _ = t.ingest(Snap::from_payload(&cs2_payload("warmup", "live", "CT", 0, 0, None)));
        let warmup_ev = t.ingest(Snap::from_payload(&cs2_payload("warmup", "live", "CT", 2, 2, None)));
        assert!(!warmup_ev.iter().any(|e| e.kind == "player.kill" || e.kind == "player.multikill"));

        let mut spec = cs2_payload("live", "over", "Spectator", 3, 3, None);
        spec["round"]["win_team"] = json!("CT");
        let spec_ev = t.ingest(Snap::from_payload(&spec));
        assert!(!spec_ev.iter().any(|e| e.kind == "player.clutch" || e.kind == "player.kill"));
    }

    #[test]
    fn cs2_round_over_kill_precedes_round_over_and_verifies_clutch() {
        let mut t = Tracker::default();
        let mates_alive = json!({
            "100": { "team": "CT", "state": { "health": 100 } },
            "101": { "team": "CT", "state": { "health": 100 } }
        });
        let _ = t.ingest(Snap::from_payload(&cs2_payload("live", "live", "CT", 0, 0, Some(mates_alive.clone()))));
        let _ = t.ingest(Snap::from_payload(&cs2_payload("live", "live", "CT", 4, 4, Some(mates_alive))));

        let mates_dead = json!({
            "100": { "team": "CT", "state": { "health": 15 } },
            "101": { "team": "CT", "state": { "health": 0 } }
        });
        let mut over = cs2_payload("live", "over", "CT", 5, 5, Some(mates_dead));
        over["player"]["state"]["health"] = json!(15);
        over["round"]["win_team"] = json!("CT");
        let evs = t.ingest(Snap::from_payload(&over));
        let kinds: Vec<&str> = evs.iter().map(|e| e.kind.as_str()).collect();
        let kill_idx = kinds.iter().position(|k| *k == "player.kill").unwrap();
        let ace_idx = kinds.iter().position(|k| *k == "player.ace").unwrap();
        let clutch_idx = kinds.iter().position(|k| *k == "player.clutch").unwrap();
        let over_idx = kinds.iter().position(|k| *k == "round.over").unwrap();
        assert!(kill_idx < over_idx);
        assert!(ace_idx < over_idx);
        assert_eq!(evs[clutch_idx].data["verified_clutch"], json!(true));
        assert_eq!(evs[clutch_idx].data["alive_teammates"], json!(0));
    }
}


