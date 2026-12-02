#![allow(dead_code, unused_imports)]
use std::collections::{HashMap, HashSet};
use std::io::{self, SeekFrom};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use async_trait::async_trait;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{interval, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use crate::core::{LocalLauncherIdentity, persist_cached_launcher_identity};
use crate::tracker::event_bus::{
    now_ms, pause, Confidence, Event, EventReader, EventSink, EventSource, Registration,
    SourceError, MAX_BUFFER, MAX_HTTP_BODY, MAX_LINE_LEN,
};
use crate::games::definitions::*;
use crate::games::detection::*;
use crate::games::event_mapping::*;
use crate::games::event_mapping::compile_re;
use super::*;


pub struct ValorantSource {
    name: String,
    log_path: PathBuf,
    from_start: bool,
    poll: Duration,
}

impl ValorantSource {
    pub fn new(log_path: impl Into<PathBuf>) -> Self {
        Self {
            name: "valorant_shooter_log".into(),
            log_path: log_path.into(),
            from_start: false,
            poll: Duration::from_millis(100),
        }
    }

    pub fn from_start(mut self, yes: bool) -> Self {
        self.from_start = yes;
        self
    }

    pub fn poll_every(mut self, every: Duration) -> Self {
        self.poll = every.max(Duration::from_millis(50));
        self
    }

    pub fn path(&self) -> &Path {
        &self.log_path
    }
}

fn format_valorant_shipping_version(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.contains("-shipping-") {
        return trimmed.to_string();
    }
    static VAL_SHIP_VER_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = VAL_SHIP_VER_RE
        .get_or_init(|| compile_re(r"^(release-[0-9]+\.[0-9]+)-([0-9]+-[0-9]+)$"));
    if let Some(caps) = re.captures(trimmed) {
        let p1 = caps.get(1).map_or("", |m| m.as_str());
        let p2 = caps.get(2).map_or("", |m| m.as_str());
        if !p1.is_empty() && !p2.is_empty() {
            return format!("{p1}-shipping-{p2}");
        }
    }
    trimmed.to_string()
}

fn extract_valorant_shard_and_version_from_log() -> (String, String) {
    let (s, v, _, _) = extract_valorant_log_metadata();
    (s, v)
}

pub(crate) async fn fetch_riot_local_session_identity(
    client: &reqwest::Client,
    port: u16,
    password: &str,
) -> (Option<String>, Option<String>) {
    let mut puuid_out = None;
    let mut riot_id_out = None;

    for ep in [
        format!("https://127.0.0.1:{port}/chat/v1/session"),
        format!("https://127.0.0.1:{port}/player-account/aliases/v1/active"),
        format!("https://127.0.0.1:{port}/rso-auth/v1/authorization/userinfo"),
    ] {
        if let Ok(resp) = client
            .get(&ep)
            .basic_auth("riot", Some(password))
            .send()
            .await
        {
            if let Ok(body) = resp.json::<Value>().await {
                if puuid_out.is_none() {
                    if let Some(p) = body
                        .get("puuid")
                        .or_else(|| body.get("sub"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        puuid_out = Some(p.to_string());
                    }
                }
                if riot_id_out.is_none() {
                    let g_name = body
                        .get("game_name")
                        .or_else(|| body.get("gameName"))
                        .or_else(|| body.pointer("/acct/game_name"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let g_tag = body
                        .get("game_tag")
                        .or_else(|| body.get("tag_line"))
                        .or_else(|| body.get("tagLine"))
                        .or_else(|| body.pointer("/acct/tag_line"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if !g_name.is_empty() {
                        riot_id_out = Some(if g_tag.is_empty() {
                            g_name.to_string()
                        } else {
                            format!("{g_name}#{g_tag}")
                        });
                    }
                }
            }
        }
    }

    if puuid_out.is_none() {
        let ent_url = format!("https://127.0.0.1:{port}/entitlements/v1/token");
        if let Ok(resp) = client
            .get(&ent_url)
            .basic_auth("riot", Some(password))
            .send()
            .await
        {
            if let Ok(body) = resp.json::<Value>().await {
                if let Some(sub) = body
                    .get("subject")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    puuid_out = Some(sub.to_string());
                }
            }
        }
    }

    if riot_id_out.is_none() {
        let (shard, client_ver) = extract_valorant_shard_and_version_from_log();
        if let (Some(ref puuid), false) = (&puuid_out, shard.is_empty()) {
            let ent_url = format!("https://127.0.0.1:{port}/entitlements/v1/token");
            if let Ok(ent_resp) = client
                .get(&ent_url)
                .basic_auth("riot", Some(password))
                .send()
                .await
            {
                if let Ok(ent_json) = ent_resp.json::<Value>().await {
                    let access_token = ent_json.get("accessToken").and_then(Value::as_str);
                    let ent_token = ent_json.get("token").and_then(Value::as_str);
                    if let (Some(at), Some(et)) = (access_token, ent_token) {
                        let platform_b64 = "ew0KCSJwbGF0Zm9ybVR5cGUiOiAiUEMiLA0KCSJwbGF0Zm9ybU9TIjogIldpbmRvd3MiLA0KCSJwbGF0Zm9ybU9TVmVyc2lvbiI6ICIxMC4wLjE5MDQyLjEuMjU2LjY0Yml0IiwNCgkicGxhdGZvcm1DaGlwc2V0IjogIlVua25vd24iDQp9";
                        let ns_url = format!("https://pd.{shard}.a.pvp.net/name-service/v2/players");
                        if let Ok(pub_client) = build_public_http_client(Duration::from_millis(2000)) {
                            if let Ok(resp) = pub_client
                                .put(&ns_url)
                                .header("Authorization", format!("Bearer {at}"))
                                .header("X-Riot-Entitlements-JWT", et)
                                .header("X-Riot-ClientPlatform", platform_b64)
                                .header("X-Riot-ClientVersion", &client_ver)
                                .json(&serde_json::json!([puuid]))
                                .send()
                                .await
                            {
                                if let Ok(arr) = resp.json::<Vec<Value>>().await {
                                    if let Some(first) = arr.first() {
                                        let gn = first.get("GameName").and_then(Value::as_str).unwrap_or("").trim();
                                        let tl = first.get("TagLine").and_then(Value::as_str).unwrap_or("").trim();
                                        if !gn.is_empty() {
                                            riot_id_out = Some(if tl.is_empty() {
                                                gn.to_string()
                                            } else {
                                                format!("{gn}#{tl}")
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(ref rid) = riot_id_out {
        persist_cached_launcher_identity(LocalLauncherIdentity {
            launcher: "Riot Games".to_string(),
            display_id: rid.clone(),
            account_id: puuid_out.clone().unwrap_or_default(),
            region_or_tag: "Verified Lockfile".to_string(),
            online_status: "Connected".to_string(),
        });
    }
    (puuid_out, riot_id_out)
}

pub(crate) async fn fetch_valorant_recent_match_details_local(
    client: &reqwest::Client,
    port: u16,
    password: &str,
    puuid: &str,
    riot_id: Option<&str>,
) -> Vec<Value> {
    let mut results = Vec::new();
    let ent_url = format!("https://127.0.0.1:{port}/entitlements/v1/token");
    let Ok(ent_resp) = client
        .get(&ent_url)
        .basic_auth("riot", Some(password))
        .send()
        .await
    else {
        return results;
    };
    let Ok(ent_json) = ent_resp.json::<Value>().await else {
        return results;
    };
    let Some(access_token) = ent_json.get("accessToken").and_then(Value::as_str) else {
        return results;
    };
    let Some(ent_token) = ent_json.get("token").and_then(Value::as_str) else {
        return results;
    };

    let (mut shard, mut client_ver, _, log_match_ids) = extract_valorant_log_metadata();
    if shard.is_empty() {
        let ext_url = format!("https://127.0.0.1:{port}/product-session/v1/external-sessions");
        if let Ok(r) = client.get(&ext_url).basic_auth("riot", Some(password)).send().await {
            if let Ok(v) = r.json::<Value>().await {
                let s_txt = v.to_string();
                static ARES_DEP_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
                let dep_re = ARES_DEP_RE.get_or_init(|| compile_re(r"-ares-deployment=([a-z0-9]+)"));
                if let Some(c) = dep_re.captures(&s_txt).and_then(|c| c.get(1)) {
                    let reg = c.as_str();
                    shard = match reg {
                        "latam" | "br" | "na" | "pbe" => "na".to_string(),
                        "eu" | "tr" | "mena" => "eu".to_string(),
                        "kr" => "kr".to_string(),
                        _ => "ap".to_string(),
                    };
                }
            }
        }
    }
    if shard.is_empty() {
        shard = "eu".to_string();
    }
    if let Ok(pub_client) = build_public_http_client(Duration::from_millis(3500)) {
        if let Ok(v_resp) = pub_client.get("https://valorant-api.com/v1/version").send().await {
            if let Ok(v_json) = v_resp.json::<Value>().await {
                if let Some(rcv) = v_json.pointer("/data/riotClientVersion").and_then(Value::as_str) {
                    let trimmed = rcv.trim();
                    if !trimmed.is_empty() {
                        client_ver = trimmed.to_string();
                    }
                }
            }
        }
    }

    let Ok(pd_client) = build_public_http_client(Duration::from_millis(8000)) else {
        return results;
    };
    let platform_b64 = "ew0KCSJwbGF0Zm9ybVR5cGUiOiAiUEMiLA0KCSJwbGF0Zm9ybU9TIjogIldpbmRvd3MiLA0KCSJwbGF0Zm9ybU9TVmVyc2lvbiI6ICIxMC4wLjE5MDQyLjEuMjU2LjY0Yml0IiwNCgkicGxhdGZvcm1DaGlwc2V0IjogIlVua25vd24iDQp9";
    let mut candidate_match_ids: Vec<String> = Vec::new();

    for (start_idx, end_idx) in [(0u32, 20u32), (20u32, 40u32), (40u32, 60u32)] {
        let hist_url = format!(
            "https://pd.{shard}.a.pvp.net/match-history/v1/history/{puuid}?startIndex={start_idx}&endIndex={end_idx}"
        );
        if let Ok(hist_resp) = pd_client
            .get(&hist_url)
            .header("Authorization", format!("Bearer {access_token}"))
            .header("X-Riot-Entitlements-JWT", ent_token)
            .header("X-Riot-ClientPlatform", platform_b64)
            .header("X-Riot-ClientVersion", &client_ver)
            .send()
            .await
        {
            if let Ok(hist_json) = hist_resp.json::<Value>().await {
                if let Some(history_arr) = hist_json.get("History").and_then(Value::as_array) {
                    if history_arr.is_empty() {
                        break;
                    }
                    for item in history_arr.iter() {
                        if let Some(mid) = item.get("MatchID").and_then(Value::as_str) {
                            if !candidate_match_ids.contains(&mid.to_string()) {
                                candidate_match_ids.push(mid.to_string());
                            }
                        }
                    }
                } else {
                    break;
                }
            }
        }
    }

    for mid in log_match_ids {
        if !candidate_match_ids.contains(&mid) {
            candidate_match_ids.push(mid);
        }
    }

    let allied_subjects = |pls: &[Value], tid: &str, my_sub: &str| -> Vec<String> {
        pls.iter()
            .filter_map(|p| {
                let s = p.get("subject").and_then(Value::as_str)?;
                let t = p.get("teamId").and_then(Value::as_str)?;
                if s != my_sub && t.eq_ignore_ascii_case(tid) {
                    Some(s.to_string())
                } else {
                    None
                }
            })
            .collect()
    };

    static FETCHED_VAL_MATCHES: std::sync::OnceLock<Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let seen_cache = FETCHED_VAL_MATCHES.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    for match_id in candidate_match_ids.into_iter().take(25) {
        if let Ok(g) = seen_cache.lock() {
            if g.contains(&match_id) {
                continue;
            }
        }
        let det_url = format!("https://pd.{shard}.a.pvp.net/match-details/v1/matches/{match_id}");
        let Ok(det_resp) = pd_client
            .get(&det_url)
            .header("Authorization", format!("Bearer {access_token}"))
            .header("X-Riot-Entitlements-JWT", ent_token)
            .header("X-Riot-ClientPlatform", platform_b64)
            .header("X-Riot-ClientVersion", &client_ver)
            .send()
            .await
        else {
            continue;
        };
        if det_resp.status().as_u16() == 429 {
            let retry_s = det_resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(5)
                .clamp(1, 30);
            tokio::time::sleep(Duration::from_secs(retry_s)).await;
            break;
        }
        if det_resp.status().is_success() {
            if let Ok(mut g) = seen_cache.lock() {
                if g.len() >= 256 {
                    g.clear();
                }
                g.insert(match_id.clone());
            }
        }
        let Ok(det) = det_resp.json::<Value>().await else {
            continue;
        };
        let Some(players) = det.get("players").and_then(Value::as_array) else {
            continue;
        };
        let Some(me) = players
            .iter()
            .find(|p| p.get("subject").and_then(Value::as_str) == Some(puuid))
        else {
            continue;
        };
        let raw_map = det
            .pointer("/matchInfo/mapId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let map_name = ValorantTracker::normalize_valorant_map(raw_map).unwrap_or("");
        let queue_id_raw = det
            .pointer("/matchInfo/queueID")
            .and_then(Value::as_str)
            .unwrap_or("");
        let queue_low = queue_id_raw.trim().to_lowercase();
        if matches!(queue_low.as_str(), "skirmish" | "custom" | "range" | "practice" | "warmup")
            || map_name.eq_ignore_ascii_case("Skirmish")
            || raw_map.to_lowercase().contains("skirmish")
            || raw_map.to_lowercase().contains("range")
        {
            continue;
        }
        let norm_q = crate::stats::models::normalize_game_mode("valorant", queue_id_raw);
        let queue_id = if norm_q.is_empty() {
            "Unrated".to_string()
        } else {
            norm_q
        };
        let start_ms = det
            .pointer("/matchInfo/gameStartMillis")
            .and_then(Value::as_u64)
            .unwrap_or_else(now_ms);
        let len_ms = det
            .pointer("/matchInfo/gameLengthMillis")
            .and_then(Value::as_u64)
            .unwrap_or(1_800_000);
        let char_id = me.get("characterId").and_then(Value::as_str).unwrap_or("");
        let agent = ValorantTracker::normalize_valorant_agent(char_id).unwrap_or("");
        let team_id = me.get("teamId").and_then(Value::as_str).unwrap_or("Blue");
        let kills = me.pointer("/stats/kills").and_then(Value::as_u64).unwrap_or(0) as u32;
        let deaths = me.pointer("/stats/deaths").and_then(Value::as_u64).unwrap_or(0) as u32;
        let assists = me.pointer("/stats/assists").and_then(Value::as_u64).unwrap_or(0) as u32;
        if kills == 0 && deaths == 0 && assists == 0 {
            continue;
        }
        let score = me.pointer("/stats/score").and_then(Value::as_u64).unwrap_or(0) as u32;
        let reported_rounds = me
            .pointer("/stats/roundsPlayed")
            .and_then(Value::as_u64)
            .filter(|&r| r > 0)
            .map(|r| r as u32);

        let allies = allied_subjects(players, team_id, puuid);
        let mut headshots = 0u32;
        let mut bodyshots = 0u32;
        let mut legshots = 0u32;
        let mut damage_dealt = 0u32;
        let mut multikills = 0u32;
        let mut aces = 0u32;
        let mut clutches = 0u32;
        let mut mvps = 0u32;
        let mut weapon_counts: HashMap<&'static str, u32> = HashMap::new();

        if let Some(rounds) = det.get("roundResults").and_then(Value::as_array) {
            for r in rounds {
                let winning_team = r.get("winningTeam").and_then(Value::as_str).unwrap_or("");
                let round_won = winning_team.eq_ignore_ascii_case(team_id);
                if let Some(pstats) = r.get("playerStats").and_then(Value::as_array) {
                    let mut dead_allies: HashSet<&str> = HashSet::new();
                    let mut last_ally_death_time = 0u64;
                    let mut i_died_in_round = false;
                    let mut max_round_score = 0u64;
                    let mut my_round_score = 0u64;
                    let mut my_last_kill_time = 0u64;

                    for ps in pstats {
                        let ps_sub = ps.get("subject").and_then(Value::as_str).unwrap_or("");
                        let ps_score = ps.get("score").and_then(Value::as_u64).unwrap_or(0);
                        let is_my_team = ps_sub == puuid || allies.iter().any(|a| *a == ps_sub);
                        if is_my_team && ps_score > max_round_score {
                            max_round_score = ps_score;
                        }
                        if ps_sub == puuid {
                            my_round_score = ps_score;
                        }
                        if let Some(k_arr) = ps.get("kills").and_then(Value::as_array) {
                            for k_ev in k_arr {
                                let victim = k_ev.get("victim").and_then(Value::as_str).unwrap_or("");
                                let r_time = k_ev
                                    .get("roundTime")
                                    .or_else(|| k_ev.get("timeSinceRoundStartMillis"))
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0);
                                if victim == puuid {
                                    i_died_in_round = true;
                                } else if allies.iter().any(|a| a == victim) {
                                    dead_allies.insert(victim);
                                    if r_time > last_ally_death_time {
                                        last_ally_death_time = r_time;
                                    }
                                }
                                if ps_sub == puuid && r_time > my_last_kill_time {
                                    my_last_kill_time = r_time;
                                }
                            }
                        }
                    }

                    if round_won && my_round_score > 0 && my_round_score >= max_round_score {
                        mvps += 1;
                    }

                    if let Some(my_round) = pstats
                        .iter()
                        .find(|ps| ps.get("subject").and_then(Value::as_str) == Some(puuid))
                    {
                        if let Some(dmg_arr) = my_round.get("damage").and_then(Value::as_array) {
                            for d in dmg_arr {
                                headshots += d.get("headshots").and_then(Value::as_u64).unwrap_or(0) as u32;
                                bodyshots += d.get("bodyshots").and_then(Value::as_u64).unwrap_or(0) as u32;
                                legshots += d.get("legshots").and_then(Value::as_u64).unwrap_or(0) as u32;
                                damage_dealt += d.get("damage").and_then(Value::as_u64).unwrap_or(0) as u32;
                            }
                        }
                        if let Some(k_arr) = my_round.get("kills").and_then(Value::as_array) {
                            let rk = k_arr
                                .iter()
                                .filter(|k_ev| {
                                    let killer_ok = k_ev
                                        .get("killer")
                                        .and_then(Value::as_str)
                                        .map_or(true, |k| k == puuid);
                                    let victim_not_me = k_ev
                                        .get("victim")
                                        .and_then(Value::as_str)
                                        != Some(puuid);
                                    killer_ok && victim_not_me
                                })
                                .count() as u32;
                            if rk >= 2 {
                                multikills += 1;
                            }
                            if rk >= 5 {
                                aces += 1;
                            }
                            let is_true_clutch = round_won
                                && !i_died_in_round
                                && !allies.is_empty()
                                && dead_allies.len() >= allies.len()
                                && (rk >= 1 && (my_last_kill_time >= last_ally_death_time || rk >= 2));
                            if is_true_clutch {
                                clutches += 1;
                            }
                            for k_ev in k_arr {
                                if let Some(item_id) = k_ev
                                    .pointer("/finishingDamage/damageItem")
                                    .and_then(Value::as_str)
                                {
                                    if let Some(w_name) = ValorantTracker::normalize_valorant_weapon(item_id) {
                                        *weapon_counts.entry(w_name).or_insert(0) += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let fav_weapon = weapon_counts
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
            .map(|(w, _)| w.to_string())
            .unwrap_or_default();

        let comp_tier = me.pointer("/stats/competitiveTier").or_else(|| me.get("competitiveTier")).and_then(Value::as_u64).unwrap_or(0);
        let rank_label = match comp_tier {
            3 => "Iron 1",
            4 => "Iron 2",
            5 => "Iron 3",
            6 => "Bronze 1",
            7 => "Bronze 2",
            8 => "Bronze 3",
            9 => "Silver 1",
            10 => "Silver 2",
            11 => "Silver 3",
            12 => "Gold 1",
            13 => "Gold 2",
            14 => "Gold 3",
            15 => "Platinum 1",
            16 => "Platinum 2",
            17 => "Platinum 3",
            18 => "Diamond 1",
            19 => "Diamond 2",
            20 => "Diamond 3",
            21 => "Ascendant 1",
            22 => "Ascendant 2",
            23 => "Ascendant 3",
            24 => "Immortal 1",
            25 => "Immortal 2",
            26 => "Immortal 3",
            27 => "Radiant",
            _ => "",
        };

        let mut won = None;
        let mut ally_score = None;
        let mut enemy_score = None;
        if let Some(teams) = det.get("teams").and_then(Value::as_array) {
            for t in teams {
                let tid = t.get("teamId").and_then(Value::as_str).unwrap_or("");
                let r_won = t.get("roundsWon").and_then(Value::as_i64);
                if tid.eq_ignore_ascii_case(team_id) {
                    won = t.get("won").and_then(Value::as_bool);
                    ally_score = r_won;
                } else {
                    enemy_score = r_won;
                }
            }
        }

        let g_name = me.get("gameName").and_then(Value::as_str).unwrap_or("").trim();
        let g_tag = me.get("tagLine").and_then(Value::as_str).unwrap_or("").trim();
        let player_id_str = if !g_name.is_empty() {
            let full_id = if g_tag.is_empty() {
                g_name.to_string()
            } else {
                format!("{g_name}#{g_tag}")
            };
            persist_cached_launcher_identity(LocalLauncherIdentity {
                launcher: "Riot Games".to_string(),
                display_id: full_id.clone(),
                account_id: puuid.to_string(),
                region_or_tag: shard.to_uppercase(),
                online_status: "Verified Match Telemetry".to_string(),
            });
            full_id
        } else {
            riot_id.unwrap_or("").to_string()
        };

        results.push(json!({
            "match_id": format!("valorant_{match_id}"),
            "game": "valorant",
            "map": map_name,
            "mode": queue_id,
            "hero": agent,
            "player_identity": player_id_str,
            "rank_or_tier": rank_label,
            "favorite_weapon": fav_weapon,
            "started_at_ms": start_ms,
            "ended_at_ms": start_ms.saturating_add(len_ms),
            "duration_secs": len_ms / 1000,
            "kills": kills,
            "deaths": deaths,
            "assists": assists,
            "headshots": headshots,
            "bodyshots": bodyshots,
            "legshots": legshots,
            "damage_dealt": damage_dealt,
            "combat_score": score,
            "rounds_played": reported_rounds.or_else(|| match (ally_score, enemy_score) {
                (Some(a), Some(e)) if a >= 0 && e >= 0 && a + e > 0 => Some((a + e) as u32),
                _ => None,
            }),
            "score_kind": "match_total",
            "multikills": multikills,
            "aces": aces,
            "clutches": clutches,
            "mvps": mvps,
            "won": won,
            "ally_score": ally_score,
            "enemy_score": enemy_score,
        }));
    }
    results
}

async fn fetch_riot_local_puuid(
    client: &reqwest::Client,
    port: u16,
    password: &str,
) -> Option<String> {
    let session_url = format!("https://127.0.0.1:{port}/chat/v1/session");
    if let Ok(resp) = client
        .get(&session_url)
        .basic_auth("riot", Some(password))
        .send()
        .await
    {
        if let Ok(body) = resp.json::<Value>().await {
            if let Some(puuid) = body
                .get("puuid")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(puuid.to_string());
            }
        }
    }

    let ent_url = format!("https://127.0.0.1:{port}/entitlements/v1/token");
    if let Ok(resp) = client
        .get(&ent_url)
        .basic_auth("riot", Some(password))
        .send()
        .await
    {
        if let Ok(body) = resp.json::<Value>().await {
            if let Some(sub) = body
                .get("subject")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(sub.to_string());
            }
        }
    }

    let rso_url = format!("https://127.0.0.1:{port}/rso-auth/v1/authorization/userinfo");
    if let Ok(resp) = client
        .get(&rso_url)
        .basic_auth("riot", Some(password))
        .send()
        .await
    {
        if let Ok(body) = resp.json::<Value>().await {
            if let Some(sub) = body
                .get("sub")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(sub.to_string());
            }
        }
    }

    None
}

async fn poll_valorant_riot_presence(
    sink: EventSink,
    tracker: Arc<Mutex<ValorantTracker>>,
    presence_connected: Arc<std::sync::atomic::AtomicBool>,
    cancel: CancellationToken,
) {
    let Ok(client) = build_loopback_http_client(Duration::from_millis(1200)) else {
        return;
    };

    let mut ticker = interval(Duration::from_millis(2500));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut prev_ally_score: Option<i64> = None;
    let mut prev_enemy_score: Option<i64> = None;
    let mut prev_loop_state = String::new();
    let mut cached_port: u16 = 0;
    let mut cached_password = String::new();
    let mut local_puuid: Option<String> = None;
    let mut local_riot_id: Option<String> = None;
    let mut synced_initial_history = false;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = ticker.tick() => {}
        }

        if cached_port == 0 || cached_password.is_empty() {
            let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") else {
                continue;
            };
            let lockfile_path = PathBuf::from(local_app_data).join("Riot Games/Riot Client/Config/lockfile");
            let Ok(mut file) = open_shared_read(&lockfile_path).await else {
                continue;
            };
            let mut content = String::new();
            if file.read_to_string(&mut content).await.is_err() {
                continue;
            }
            let parts: Vec<&str> = content.trim().split(':').collect();
            if parts.len() < 4 {
                continue;
            }
            let Ok(port) = parts[2].parse::<u16>() else {
                continue;
            };
            cached_port = port;
            cached_password = parts[3].to_string();
            local_puuid = None;
        }

        if local_puuid.is_none() {
            let (puuid, rid) = fetch_riot_local_session_identity(&client, cached_port, &cached_password).await;
            local_puuid = puuid;
            if rid.is_some() {
                local_riot_id = rid;
            }
        }
        if !synced_initial_history {
            if let Some(ref my_puuid) = local_puuid {
                synced_initial_history = true;
                for match_val in fetch_valorant_recent_match_details_local(
                    &client,
                    cached_port,
                    &cached_password,
                    my_puuid,
                    local_riot_id.as_deref(),
                )
                .await
                {
                    sink.emit("match.official_details", None, match_val);
                }
            }
        }

        let url = format!("https://127.0.0.1:{cached_port}/chat/v4/presences");
        let Ok(resp) = client
            .get(&url)
            .basic_auth("riot", Some(cached_password.as_str()))
            .send()
            .await
        else {
            cached_port = 0;
            cached_password.clear();
            local_puuid = None;
            presence_connected.store(false, std::sync::atomic::Ordering::Release);
            continue;
        };
        let Ok(body) = resp.json::<Value>().await else {
            presence_connected.store(false, std::sync::atomic::Ordering::Release);
            continue;
        };
        let Some(presences) = body.get("presences").and_then(Value::as_array) else {
            presence_connected.store(false, std::sync::atomic::Ordering::Release);
            continue;
        };

        let _valorant_count = presences
            .iter()
            .filter(|p| p.get("product").and_then(Value::as_str) == Some("valorant"))
            .count();

        let mut saw_local_presence = false;
        for p in presences {
            if p.get("product").and_then(Value::as_str) != Some("valorant") {
                continue;
            }
            let Some(ref my_puuid) = local_puuid else {
                continue;
            };
            if p.get("puuid").and_then(Value::as_str) != Some(my_puuid.as_str()) {
                continue;
            }
            let Some(priv_b64) = p.get("private").and_then(Value::as_str) else {
                continue;
            };
            let Some(decoded_json) = decode_base64_json(priv_b64) else {
                continue;
            };
            let loop_state = text(&decoded_json, "/sessionLoopState");
            let party_state = text(&decoded_json, "/partyState");
            let queue_id = text(&decoded_json, "/queueId");
            let prov_flow = text(&decoded_json, "/provisioningFlow");
            let raw_map = text(&decoded_json, "/matchMap");
            let party_id = text(&decoded_json, "/partyId");
            let party_size = opt_num(&decoded_json, "/partySize").unwrap_or(1);
            let max_party_size = opt_num(&decoded_json, "/maxPartySize").unwrap_or(5);
            let in_menus = loop_state.eq_ignore_ascii_case("MENUS");
            let match_map = if in_menus { String::new() } else { raw_map };
            let ally_score = if in_menus {
                None
            } else {
                opt_num(&decoded_json, "/partyOwnerMatchScoreAllyTeam")
            };
            let enemy_score = if in_menus {
                None
            } else {
                opt_num(&decoded_json, "/partyOwnerMatchScoreEnemyTeam")
            };

            let raw_effective_mode = if prov_flow.eq_ignore_ascii_case("ShootingRange")
                || party_state.eq_ignore_ascii_case("SOLO_PRACTICE")
                || match_map.to_lowercase().contains("poveglia")
                || match_map.to_lowercase().contains("range")
            {
                "Shooting Range".to_string()
            } else if prov_flow.eq_ignore_ascii_case("CustomGame")
                || party_state.starts_with("CUSTOM_GAME")
                || queue_id.eq_ignore_ascii_case("custom")
            {
                "Custom".to_string()
            } else {
                queue_id.clone()
            };
            let effective_mode = {
                let norm = crate::stats::models::normalize_game_mode("valorant", &raw_effective_mode);
                if norm.is_empty() {
                    raw_effective_mode
                } else {
                    norm
                }
            };

            let inferred_ingame = loop_state.eq_ignore_ascii_case("INGAME")
                || (!in_menus
                    && (!match_map.is_empty()
                        || ally_score.is_some()
                        || enemy_score.is_some()));
            let effective_loop_state = if loop_state.is_empty() && inferred_ingame {
                "INGAME".to_string()
            } else {
                loop_state.clone()
            };
            saw_local_presence = true;
            presence_connected.store(
                in_menus || inferred_ingame,
                std::sync::atomic::Ordering::Release,
            );
            sink.emit_detailed(
                "presence.update",
                None,
                Confidence::Confirmed,
                None,
                json!({
                    "session_loop_state": effective_loop_state,
                    "party_state": party_state,
                    "mode": effective_mode,
                    "queue_id": queue_id,
                    "provisioning_flow": prov_flow,
                    "map": match_map,
                    "party_id": party_id,
                    "party_size": party_size,
                    "party_max": max_party_size,
                    "ally_score": ally_score,
                    "enemy_score": enemy_score,
                }),
            );

            if !effective_loop_state.is_empty() {
                let now_pres = Instant::now();
                let (emit_start, emit_end) = match tracker.lock() {
                    Ok(mut t) => {
                        t.sync_presence_state(&effective_loop_state, &queue_id, &prov_flow, now_pres)
                    }
                    Err(p) => p.into_inner().sync_presence_state(
                        &effective_loop_state,
                        &queue_id,
                        &prov_flow,
                        now_pres,
                    ),
                };
                if effective_loop_state.eq_ignore_ascii_case("INGAME") {
                    crate::tracker::set_live_phase("valorant", "INGAME", None);
                    if emit_start {
                        sink.emit_inferred(
                            "match.start",
                            None,
                            json!({
                                "queue_id": queue_id,
                                "provisioning_flow": prov_flow,
                                "via": "riot_presence",
                            }),
                        );
                    }
                } else if emit_end {
                    crate::tracker::set_live_phase("valorant", &effective_loop_state, None);
                    prev_ally_score = None;
                    prev_enemy_score = None;
                    sink.emit_inferred(
                        "match.end",
                        None,
                        json!({
                            "session_loop_state": effective_loop_state,
                            "player_identity": local_riot_id,
                            "via": "riot_presence",
                        }),
                    );
                    if let Some(ref my_puuid) = local_puuid {
                        for match_val in fetch_valorant_recent_match_details_local(
                            &client,
                            cached_port,
                            &cached_password,
                            my_puuid,
                            local_riot_id.as_deref(),
                        )
                        .await
                        {
                            sink.emit("match.official_details", None, match_val);
                        }
                    }
                } else if effective_loop_state != prev_loop_state {
                    crate::tracker::set_live_phase("valorant", &effective_loop_state, None);
                }
                prev_loop_state = effective_loop_state;
            }

            let ally_increased = matches!((prev_ally_score, ally_score), (Some(pa), Some(ca)) if ca > pa);
            let enemy_increased = matches!((prev_enemy_score, enemy_score), (Some(pe), Some(ce)) if ce > pe);
            if ally_increased || enemy_increased {
                sink.emit_detailed(
                    "round.end",
                    None,
                    Confidence::Confirmed,
                    None,
                    json!({
                        "won": Some(ally_increased),
                        "ally_score": ally_score,
                        "enemy_score": enemy_score,
                        "via": "riot_presence",
                    }),
                );
                let mut t = tracker.lock().unwrap_or_else(|p| p.into_inner());
                t.combat.reset_round();
            }
            prev_ally_score = ally_score;
            prev_enemy_score = enemy_score;
            break;
        }
        if !saw_local_presence {
            presence_connected.store(false, std::sync::atomic::Ordering::Release);
        }
    }
}

fn decode_base64_json(input: &str) -> Option<Value> {
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if clean.is_empty() {
        return None;
    }
    let val_of = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((clean.len() * 3) / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in clean {
        if b == b'=' {
            break;
        }
        let v = val_of(b)?;
        buf = (buf << 6) | (v as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    serde_json::from_slice(&out).ok()
}

#[async_trait]
impl EventSource for ValorantSource {
    fn name(&self) -> &str {
        &self.name
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let tracker = Arc::new(Mutex::new(ValorantTracker::new()));

        let presence_connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pres_sink = sink.clone();
        let pres_tracker = tracker.clone();
        let pres_conn = presence_connected.clone();
        let pres_cancel = cancel.child_token();
        let pres_task = tokio::spawn(async move {
            poll_valorant_riot_presence(pres_sink, pres_tracker, pres_conn, pres_cancel).await;
        });

        let log_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hud_sink = sink.clone();
        let hud_tracker = tracker.clone();
        let hud_conn = presence_connected.clone();
        let hud_log_active = log_active.clone();
        let hud_cancel = cancel.child_token();
        let hud_task = tokio::spawn(async move {
            run_valorant_hud_loop(hud_sink, hud_tracker, hud_conn, hud_log_active, hud_cancel).await;
        });


        let mut pos: Option<u64> = None;
        let mut identity: Option<FileIdentity> = None;
        let mut carry: Vec<u8> = Vec::new();
        let mut discarding_oversized_line = false;
        let mut ticker = interval(self.poll);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = pres_task.await;
                    let _ = hud_task.await;
                    return Ok(());
                }
                _ = ticker.tick() => {}
            }
            let Ok(meta) = tokio::fs::metadata(&self.log_path).await else {
                log_active.store(false, std::sync::atomic::Ordering::Release);
                if pos.is_some() {
                    pos = None;
                    identity = None;
                    carry.clear();
                    discarding_oversized_line = false;
                }
                continue;
            };
            log_active.store(true, std::sync::atomic::Ordering::Release);

            let cur_id = FileIdentity::from_path(&self.log_path, &meta);
            let len = meta.len();

            let rotated_by_id = identity.is_some_and(|prev| prev != cur_id);

            if pos.is_none() && !self.from_start && len > 0 {
                if let Ok(mut init_file) = open_shared_read(&self.log_path).await {
                    let tail_start = len.saturating_sub(512 * 1024);
                    if init_file.seek(SeekFrom::Start(tail_start)).await.is_ok() {
                        let mut init_buf = Vec::with_capacity((len - tail_start) as usize);
                        if init_file.take(512 * 1024).read_to_end(&mut init_buf).await.is_ok() {
                            let text_tail = String::from_utf8_lossy(&init_buf);
                            if let Ok(mut t) = tracker.lock() {
                                for raw_l in text_tail.lines() {
                                    let l = raw_l.trim();
                                    if l.contains("LogMapLoadModel:") || l.contains("LogGameFlowStateManager:") || l.contains("Characters/") {
                                        let _ = t.ingest_line(l);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let start = match pos {
                None if self.from_start => 0,
                None => len,
                Some(p) if len < p || rotated_by_id => {
                    carry.clear();
                    discarding_oversized_line = false;
                    0
                }
                Some(p) => p,
            };
            identity = Some(cur_id);

            if start >= len {
                pos = Some(start.min(len));
                continue;
            }
            let Ok(mut file) = open_shared_read(&self.log_path).await else {
                continue;
            };
            if file.seek(SeekFrom::Start(start)).await.is_err() {
                continue;
            }
            let to_read = (len - start).min(256 * 1024);
            let mut chunk = Vec::with_capacity(to_read as usize);
            let read = match file.take(to_read).read_to_end(&mut chunk).await {
                Ok(n) => n,
                Err(e) => {
                    sink.emit("source.warning", None, json!({ "io_error": e.to_string() }));
                    continue;
                }
            };
            if read == 0 {
                continue;
            }
            pos = Some(start + read as u64);
            carry.extend_from_slice(&chunk);

            while let Some(i) = carry.iter().position(|b| *b == b'\n') {
                let raw: Vec<u8> = carry.drain(..=i).collect();
                if discarding_oversized_line {
                    discarding_oversized_line = false;
                    continue;
                }
                let text_line = String::from_utf8_lossy(&raw);
                let line = text_line.trim_end_matches(&['\r', '\n'][..]);
                if line.len() > MAX_LINE_LEN {
                    sink.emit(
                        "source.warning",
                        None,
                        json!({ "reason": "line_exceeded_max_length", "len": line.len() }),
                    );
                    continue;
                }
                if !line.is_empty() {
                    let events = match tracker.lock() {
                        Ok(mut t) => t.ingest_line(line),
                        Err(p) => p.into_inner().ingest_line(line),
                    };
                    for ev in events {
                        sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
                    }
                }
            }
            if carry.len() > MAX_LINE_LEN {
                carry.clear();
                discarding_oversized_line = true;
                sink.emit(
                    "source.warning",
                    None,
                    json!({ "reason": "oversized_unterminated_line_dropped" }),
                );
            }
        }
    }
}

pub(crate) static VALORANT_HUD_WARNING_EMITTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub const VALORANT_HUD_ONLY_WARNING: &str =
    "Valorant combat events require HUD sampling; ensure HUD visibility settings allow event capture.";

pub fn emit_valorant_hud_only_warning_once(sink: &EventSink) -> bool {
    if !VALORANT_HUD_WARNING_EMITTED.swap(true, std::sync::atomic::Ordering::AcqRel) {
        sink.emit(
            "recorder.warning",
            None,
            json!({
                "game": "valorant",
                "hud_only": true,
                "message": VALORANT_HUD_ONLY_WARNING,
            }),
        );
        return true;
    }
    false
}

