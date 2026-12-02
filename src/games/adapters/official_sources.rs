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
use super::*;

struct GsiShared {
    token: String,
    port: u16,
    sink: EventSink,
    tracker: Mutex<Tracker>,
}

pub const MAX_JSON_NESTING_DEPTH: usize = 32;

pub fn validate_loopback_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    let after_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .ok_or_else(|| "loopback client requires http:// or https:// scheme".to_string())?;
    let authority = after_scheme.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port.split(']').next().unwrap_or("").trim_start_matches('[')
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    if host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "::1" {
        Ok(())
    } else {
        Err(format!("loopback client refused non-loopback host '{host}'"))
    }
}

pub fn build_loopback_http_client(timeout: Duration) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
}

pub fn build_public_http_client(timeout: Duration) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .danger_accept_invalid_certs(false)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
}

pub fn check_json_depth(raw: &[u8], max_depth: usize) -> bool {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for &b in raw {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > max_depth {
                    return false;
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    true
}

pub fn validate_local_http_headers(
    host: Option<&str>,
    origin: Option<&str>,
    content_type: Option<&str>,
    expected_port: u16,
) -> Result<(), StatusCode> {
    if origin.is_some() {
        return Err(StatusCode::FORBIDDEN);
    }
    let Some(h) = host.map(str::trim) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let expected_v4 = format!("127.0.0.1:{expected_port}");
    let expected_local = format!("localhost:{expected_port}");
    if h != expected_v4
        && !h.eq_ignore_ascii_case(&expected_local)
        && h != "127.0.0.1"
        && !h.eq_ignore_ascii_case("localhost")
    {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Some(ct) = content_type {
        let lower = ct.to_ascii_lowercase();
        if !lower.starts_with("application/json") {
            return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
    } else {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    Ok(())
}

pub fn redact_secrets(input: &str, secrets: &[&str]) -> String {
    let mut out = input.to_string();
    for &sec in secrets {
        let trimmed = sec.trim();
        if trimmed.len() >= 4 {
            out = out.replace(trimmed, "[REDACTED]");
        }
    }
    for prefix in ["Bearer ", "Basic ", "X-Riot-Entitlements-JWT: "] {
        if let Some(idx) = out.find(prefix) {
            let start = idx + prefix.len();
            let end = out[start..]
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',')
                .map(|off| start + off)
                .unwrap_or(out.len());
            if end > start {
                out.replace_range(start..end, "[REDACTED]");
            }
        }
    }
    out
}

pub(crate) fn constant_time_eq(a: &str, b: &str) -> bool {
    let ha = Sha256::digest(a.as_bytes());
    let hb = Sha256::digest(b.as_bytes());
    ha.iter().zip(hb.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn gsi_ingest(
    State(shared): State<Arc<GsiShared>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> StatusCode {
    let host = headers.get(axum::http::header::HOST).and_then(|v| v.to_str().ok());
    let origin = headers.get(axum::http::header::ORIGIN).and_then(|v| v.to_str().ok());
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    if let Err(code) = validate_local_http_headers(host, origin, content_type, shared.port) {
        return code;
    }
    if !check_json_depth(&body, MAX_JSON_NESTING_DEPTH) {
        return StatusCode::BAD_REQUEST;
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    if !payload.is_object() {
        return StatusCode::BAD_REQUEST;
    }
    let req_token = text(&payload, "/auth/token");
    if req_token.is_empty() || !constant_time_eq(&req_token, &shared.token) {
        return StatusCode::UNAUTHORIZED;
    }
    let snap = Snap::from_payload(&payload);
    let activity = text(&payload, "/player/activity");
    let pres_data = json!({
        "activity": activity,
        "map": snap.map,
        "mode": snap.mode,
        "phase": snap.map_phase,
        "round_phase": snap.round_phase,
        "rounds_played": snap.rounds_played,
        "ct": snap.ct,
        "t": snap.t,
        "team": snap.local.as_ref().map(|l| l.team.clone()),
        "kills": snap.local.as_ref().and_then(|l| l.kills),
        "deaths": snap.local.as_ref().and_then(|l| l.deaths),
        "assists": snap.local.as_ref().and_then(|l| l.assists),
        "mvps": snap.local.as_ref().and_then(|l| l.mvps),
        "round_kills": snap.local.as_ref().and_then(|l| l.round_kills),
        "health": snap.local.as_ref().and_then(|l| l.health),
    });
    shared.sink.emit_detailed(
        "presence.update",
        None,
        Confidence::Confirmed,
        None,
        pres_data,
    );
    let events = match shared.tracker.lock() {
        Ok(mut tracker) => tracker.ingest(snap),
        Err(poisoned) => {
            let mut tracker = poisoned.into_inner();
            *tracker = Tracker::default();
            shared.sink.emit(
                "source.warning",
                None,
                json!({ "reason": "tracker_mutex_recovered_and_reset" }),
            );
            tracker.ingest(snap)
        }
    };
    for ev in events {
        shared
            .sink
            .emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
    }
    StatusCode::OK
}



pub struct GsiSource {
    addr: SocketAddr,
    token: String,
    source_name: String,
}

impl GsiSource {
    pub fn new(port: u16, token: impl Into<String>) -> Self {
        Self {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            token: token.into(),
            source_name: "gsi".into(),
        }
    }

    pub fn try_new(port: u16, token: impl Into<String>) -> Result<Self, SourceError> {
        let safe_token = validate_token(&token.into())?;
        Ok(Self {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            token: safe_token,
            source_name: "gsi".into(),
        })
    }

    pub fn config(&self) -> Result<String, SourceError> {
        let valid_token = validate_token(&self.token)?;
        Ok(crate::games::definitions::GSI_TEMPLATE
            .replace("__PORT__", &self.addr.port().to_string())
            .replace("__TOKEN__", &valid_token))
    }

    pub fn install(&self, cfg_dir: &Path) -> io::Result<PathBuf> {
        if !cfg_dir.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "CS2 cfg directory does not exist",
            ));
        }
        let cfg = self
            .config()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let path = cfg_dir.join("gamestate_integration_clotch.cfg");
        if path.exists() {
            let bak = cfg_dir.join("gamestate_integration_clotch.cfg.bak");
            let _ = std::fs::copy(&path, &bak);
        }
        let tmp_path = cfg_dir.join("gamestate_integration_clotch.cfg.tmp");
        std::fs::write(&tmp_path, cfg)?;
        std::fs::rename(&tmp_path, &path)?;
        Ok(path)
    }
}

#[async_trait]
impl EventSource for GsiSource {
    fn name(&self) -> &str {
        &self.source_name
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let token = validate_token(&self.token)?;
        let listener = TcpListener::bind(self.addr).await?;
        let shared = Arc::new(GsiShared {
            token,
            port: self.addr.port(),
            sink,
            tracker: Mutex::new(Tracker::default()),
        });
        let app = Router::new()
            .route("/gsi", post(gsi_ingest))
            .layer(DefaultBodyLimit::max(MAX_HTTP_BODY))
            .with_state(shared);
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { cancel.cancelled().await })
            .await?;
        Ok(())
    }
}

struct DotaGsiShared {
    token: String,
    port: u16,
    sink: EventSink,
    tracker: Mutex<DotaTracker>,
}

async fn dota_gsi_ingest(
    State(shared): State<Arc<DotaGsiShared>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> StatusCode {
    let host = headers.get(axum::http::header::HOST).and_then(|v| v.to_str().ok());
    let origin = headers.get(axum::http::header::ORIGIN).and_then(|v| v.to_str().ok());
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    if let Err(code) = validate_local_http_headers(host, origin, content_type, shared.port) {
        return code;
    }
    if !check_json_depth(&body, MAX_JSON_NESTING_DEPTH) {
        return StatusCode::BAD_REQUEST;
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    if !payload.is_object() {
        return StatusCode::BAD_REQUEST;
    }
    let req_token = text(&payload, "/auth/token");
    if req_token.is_empty() || !constant_time_eq(&req_token, &shared.token) {
        return StatusCode::UNAUTHORIZED;
    }
    let clock_time = payload.pointer("/map/clock_time").and_then(Value::as_f64);
    shared.sink.emit_detailed(
        "presence.update",
        clock_time,
        Confidence::Confirmed,
        None,
        json!({
            "map": text(&payload, "/map/name"),
            "state": text(&payload, "/map/game_state"),
            "hero": text(&payload, "/hero/name"),
            "level": opt_num(&payload, "/hero/level"),
            "kills": opt_num(&payload, "/player/kills"),
            "deaths": opt_num(&payload, "/player/deaths"),
            "assists": opt_num(&payload, "/player/assists"),
            "team": text(&payload, "/player/team_name"),
            "radiant_score": opt_num(&payload, "/map/radiant_score"),
            "dire_score": opt_num(&payload, "/map/dire_score"),
        }),
    );
    let events = match shared.tracker.lock() {
        Ok(mut tracker) => tracker.ingest(&payload),
        Err(poisoned) => {
            let mut tracker = poisoned.into_inner();
            *tracker = DotaTracker::default();
            tracker.ingest(&payload)
        }
    };
    for ev in events {
        shared
            .sink
            .emit_detailed(ev.kind, clock_time, ev.confidence, ev.dedup_key, ev.data);
    }
    StatusCode::OK
}

pub struct Dota2GsiSource {
    addr: SocketAddr,
    token: String,
}

impl Dota2GsiSource {
    pub fn new(port: u16, token: impl Into<String>) -> Self {
        Self {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            token: token.into(),
        }
    }

    pub fn try_new(port: u16, token: impl Into<String>) -> Result<Self, SourceError> {
        let safe_token = validate_token(&token.into())?;
        Ok(Self {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            token: safe_token,
        })
    }
}

#[async_trait]
impl EventSource for Dota2GsiSource {
    fn name(&self) -> &str {
        "dota2_gsi"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let token = validate_token(&self.token)?;
        let listener = TcpListener::bind(self.addr).await?;
        let shared = Arc::new(DotaGsiShared {
            token,
            port: self.addr.port(),
            sink,
            tracker: Mutex::new(DotaTracker::default()),
        });
        let app = Router::new()
            .route("/gsi", post(dota_gsi_ingest))
            .layer(DefaultBodyLimit::max(MAX_HTTP_BODY))
            .with_state(shared);
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { cancel.cancelled().await })
            .await?;
        Ok(())
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EventList {
    #[serde(rename = "Events")]
    events: Vec<Map<String, Value>>,
}

#[derive(Deserialize, Clone, Default)]
#[serde(default)]
struct Scores {
    kills: i64,
    deaths: i64,
    assists: i64,
    #[serde(rename = "creepScore")]
    cs: i64,
}

#[derive(Deserialize, Clone, Default)]
#[serde(default)]
pub(crate) struct Participant {
    #[serde(rename = "championName")]
    champion: String,
    #[serde(rename = "riotId")]
    riot_id: String,
    #[serde(rename = "riotIdGameName")]
    game_name: String,
    #[serde(rename = "summonerName")]
    summoner: String,
    team: String,
    level: i64,
    scores: Scores,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PlayerMatch {
    Exact,
    Inferred,
}

pub(crate) fn match_player(a: &str, b: &str) -> Option<PlayerMatch> {
    let norm = |s: &str| s.trim().to_lowercase();
    let na = norm(a);
    let nb = norm(b);
    if na.is_empty() || nb.is_empty() {
        return None;
    }
    if na.contains('#') && nb.contains('#') {
        if na == nb {
            Some(PlayerMatch::Exact)
        } else {
            None
        }
    } else {
        let base_a = na.split('#').next().unwrap_or(&na).trim();
        let base_b = nb.split('#').next().unwrap_or(&nb).trim();
        if !base_a.is_empty() && base_a == base_b {
            Some(PlayerMatch::Inferred)
        } else {
            None
        }
    }
}

pub(crate) fn same_player(a: &str, b: &str) -> bool {
    match_player(a, b).is_some()
}

impl Participant {
    fn is(&self, name: &str) -> bool {
        self.match_kind(name).is_some()
    }

    fn match_kind(&self, name: &str) -> Option<PlayerMatch> {
        let mut best: Option<PlayerMatch> = None;
        for n in [&self.riot_id, &self.game_name, &self.summoner] {
            if let Some(m) = match_player(n, name) {
                if m == PlayerMatch::Exact {
                    return Some(PlayerMatch::Exact);
                }
                best = Some(PlayerMatch::Inferred);
            }
        }
        best
    }
}

fn resolve_riot_player_match(
    me: Option<&str>,
    candidate: Option<&str>,
    roster: &[Participant],
) -> Option<PlayerMatch> {
    let (m, c) = (me?, candidate?);
    let direct = match_player(m, c);
    if direct == Some(PlayerMatch::Exact) {
        return Some(PlayerMatch::Exact);
    }
    if let Some(me_part) = roster
        .iter()
        .find(|p| p.match_kind(m) == Some(PlayerMatch::Exact))
        .or_else(|| roster.iter().find(|p| p.is(m)))
    {
        if let Some(cand_match) = me_part.match_kind(c) {
            let me_match = me_part.match_kind(m).unwrap_or(PlayerMatch::Inferred);
            if me_match == PlayerMatch::Exact && cand_match == PlayerMatch::Exact {
                return Some(PlayerMatch::Exact);
            }
            return Some(PlayerMatch::Inferred);
        }
    }
    direct
}

pub struct LeagueLiveClient {
    client: reqwest::Client,
    port: u16,
    poll: Duration,
}

impl LeagueLiveClient {
    pub fn new() -> Result<Self, SourceError> {
        Self::with_port(2999)
    }

    pub fn with_port(port: u16) -> Result<Self, SourceError> {
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_millis(1500))
            .build()?;
        Ok(Self {
            client,
            port,
            poll: Duration::from_millis(350),
        })
    }

    pub(crate) fn endpoint(&self, path: &str) -> String {
        let mut clean_path = path.trim_start_matches('/');
        if let Some(stripped) = clean_path.strip_prefix("liveclientdata/") {
            clean_path = stripped.trim_start_matches('/');
        }
        format!(
            "https://{}:{}/liveclientdata/{}",
            Ipv4Addr::LOCALHOST,
            self.port,
            clean_path
        )
    }

    async fn fetch<T: serde::de::DeserializeOwned>(&self, path: &str) -> Option<T> {
        let url = self.endpoint(path);
        if validate_loopback_url(&url).is_err() {
            return None;
        }
        let resp = match self.client.get(&url).send().await {
            Ok(r) => r,
            Err(_) => return None,
        };
        if !resp.status().is_success() {
            static LAST_LOL_ERR_MS: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let now = now_ms();
            let prev = LAST_LOL_ERR_MS.load(std::sync::atomic::Ordering::Relaxed);
            if now.saturating_sub(prev) >= 15_000 {
                LAST_LOL_ERR_MS.store(now, std::sync::atomic::Ordering::Relaxed);
                let redacted = redact_secrets(&url, &[]);
                crate::dev_probe::record_warn(
                    "LOL_LIVE_CLIENT",
                    &format!("HTTP {} for {}", resp.status().as_u16(), redacted),
                );
                eprintln!(
                    "[LOL_LIVE_CLIENT] HTTP {} for {}",
                    resp.status().as_u16(),
                    redacted
                );
            }
            return None;
        }
        resp.json().await.ok()
    }

    pub(crate) fn emit_event(
        sink: &EventSink,
        raw: &Map<String, Value>,
        me: Option<&str>,
        roster: &[Participant],
        replayed: bool,
    ) {
        let name = raw
            .get("EventName")
            .and_then(Value::as_str)
            .unwrap_or("Unknown");
        let event_id = raw.get("EventID").and_then(Value::as_i64);
        let time = raw.get("EventTime").and_then(Value::as_f64);
        let mut data = Map::new();
        for (k, v) in raw {
            if k != "EventName" && k != "EventTime" {
                data.insert(snake_case(k), normalize(v.clone()));
            }
        }
        if let Some(t) = time.filter(|t| t.is_finite() && *t > 0.0) {
            data.insert("source_ts_ms".into(), json!((t * 1000.0).round() as u64));
        }
        let field = |k: &str| raw.get(k).and_then(Value::as_str);
        let actor = field("KillerName")
            .or_else(|| field("Acer"))
            .or_else(|| field("Recipient"));
        let victim = field("VictimName");
        let is_me_match = resolve_riot_player_match(me, actor, roster);
        let is_victim_match = resolve_riot_player_match(me, victim, roster);
        let allow_inferred_local = roster.is_empty();
        let is_me = is_me_match == Some(PlayerMatch::Exact)
            || (allow_inferred_local && is_me_match.is_some());
        let victim_is_local = is_victim_match == Some(PlayerMatch::Exact)
            || (allow_inferred_local && is_victim_match.is_some());
        let mut has_inferred = (allow_inferred_local && (is_me || victim_is_local))
            || (!allow_inferred_local
                && (is_me_match == Some(PlayerMatch::Inferred)
                    || is_victim_match == Some(PlayerMatch::Inferred)));
        if allow_inferred_local && (is_me || victim_is_local) {
            data.insert("identity_known".into(), json!(false));
        }
        let assisted = raw
            .get("Assisters")
            .and_then(Value::as_array)
            .map_or(false, |a| {
                a.iter().filter_map(Value::as_str).any(|n| {
                    let pm = resolve_riot_player_match(me, Some(n), roster);
                    if pm == Some(PlayerMatch::Inferred) {
                        has_inferred = true;
                    }
                    pm.is_some()
                })
            });
        let team_of = |n: Option<&str>| {
            n.and_then(|n| roster.iter().find(|p| p.is(n)))
                .map(|p| p.team.clone())
        };
        let my_team = me.and_then(|m| team_of(Some(m)));
        let actor_team = team_of(actor).or_else(|| field("AcingTeam").map(str::to_owned));
        let ours = match (&actor_team, &my_team) {
            (Some(a), Some(m)) => Some(a == m),
            _ => None,
        };
        data.insert("by_local".into(), json!(is_me));
        data.insert("victim_is_local".into(), json!(victim_is_local));
        data.insert("assisted_by_local".into(), json!(assisted));
        if let Some(o) = ours {
            data.insert("ours".into(), json!(o));
        }
        data.insert("replayed".into(), json!(replayed));
        let confidence = if has_inferred {
            data.insert("confidence_penalty".into(), json!(true));
            Confidence::Inferred
        } else {
            Confidence::Confirmed
        };
        let payload_obj = Value::Object(data);
        let raw_kind = snake_case(name);
        let dedup_key = event_id.map(|id| format!("lol_ev:{id}:{:?}", time));
        sink.emit_detailed(
            raw_kind.clone(),
            time,
            confidence,
            dedup_key,
            payload_obj.clone(),
        );

        if replayed {
            return;
        }

        let hl_dedup = event_id.map(|id| format!("lol_hl:{id}:{:?}", time));
        match raw_kind.as_str() {
            "game_start" => {
                sink.emit_detailed("match.start", time, confidence, hl_dedup, payload_obj);
            }
            "game_end" => {
                sink.emit_detailed("match.end", time, confidence, hl_dedup, payload_obj);
            }
            "champion_kill" if is_me => {
                let mut kd = payload_obj;
                if let Some(obj) = kd.as_object_mut() {
                    obj.insert("count".into(), json!(1));
                }
                sink.emit_detailed("player.kill", time, confidence, hl_dedup, kd);
            }
            "champion_kill" if victim_is_local => {
                let mut dd = payload_obj.clone();
                if let Some(obj) = dd.as_object_mut() {
                    obj.insert("count".into(), json!(1));
                }
                let death_dedup = event_id.map(|id| format!("lol_death:{id}:{:?}", time));
                sink.emit_detailed("player.death", time, confidence, death_dedup, dd);
                if assisted {
                    let mut ad = payload_obj;
                    if let Some(obj) = ad.as_object_mut() {
                        obj.insert("count".into(), json!(1));
                    }
                    let ast_dedup = event_id.map(|id| format!("lol_assist:{id}:{:?}", time));
                    sink.emit_detailed("player.assist", time, confidence, ast_dedup, ad);
                }
            }
            "champion_kill" if assisted => {
                let mut ad = payload_obj;
                if let Some(obj) = ad.as_object_mut() {
                    obj.insert("count".into(), json!(1));
                }
                let ast_dedup = event_id.map(|id| format!("lol_assist:{id}:{:?}", time));
                sink.emit_detailed("player.assist", time, confidence, ast_dedup, ad);
            }
            "multikill" if is_me => {
                let streak = raw
                    .get("KillStreak")
                    .and_then(Value::as_i64)
                    .unwrap_or(2);
                let mut mk = payload_obj.clone();
                if let Some(obj) = mk.as_object_mut() {
                    obj.insert("count".into(), json!(streak));
                }
                sink.emit_detailed("player.multikill", time, confidence, hl_dedup.clone(), mk);
                if streak >= 5 {
                    let mut penta_payload = payload_obj.clone();
                    if let Some(obj) = penta_payload.as_object_mut() {
                        obj.insert("count".into(), json!(streak));
                        obj.insert("won".into(), json!(true));
                    }
                    let ace_dedup = event_id.map(|id| format!("lol_penta:{id}"));
                    sink.emit_detailed("player.ace", time, confidence, ace_dedup, penta_payload);
                }
            }
            "ace" if is_me => {
                sink.emit_detailed("player.ace", time, confidence, hl_dedup, payload_obj);
            }
            "first_blood" if is_me => {
                sink.emit_detailed("objective.first_blood", time, confidence, hl_dedup, payload_obj);
            }
            "dragon_kill" | "baron_kill" | "herald_kill" | "horde_kill" | "atakhan_kill"
                if is_me || assisted || ours == Some(true) =>
            {
                sink.emit_detailed("objective.secured", time, confidence, hl_dedup, payload_obj);
            }
            _ => {}
        }
    }
}

#[async_trait]
impl EventSource for LeagueLiveClient {
    fn name(&self) -> &str {
        "live_client"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let mut last_id: Option<i64> = None;
        let mut me: Option<String> = None;
        let mut roster: Vec<Participant> = Vec::new();
        let mut last_scores: Option<(i64, i64, i64, i64, i64)> = None;
        let mut in_session = false;
        let mut tick: u64 = 0;
        let mut ticker = interval(self.poll);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = ticker.tick() => {}
            }
            tick += 1;
            let Some(list) = self.fetch::<EventList>("eventdata").await else {
                if in_session {
                    in_session = false;
                    last_id = None;
                    me = None;
                    roster.clear();
                    last_scores = None;
                    sink.emit("match.leave", None, Value::Null);
                }
                continue;
            };
            if !in_session {
                in_session = true;
            }
            let id_of = |e: &Map<String, Value>| e.get("EventID").and_then(Value::as_i64);
            let max_id = list.events.iter().filter_map(id_of).max();
            if let (Some(l), Some(m)) = (last_id, max_id) {
                if m < l {
                    last_id = None;
                    last_scores = None;
                    me = None;
                    roster.clear();
                }
            }
            let first_batch = last_id.is_none();
            let latest_time = list
                .events
                .iter()
                .filter_map(|e| e.get("EventTime").and_then(Value::as_f64))
                .fold(0.0, f64::max);
            let replayed = first_batch && latest_time > 15.0;
            let fresh: Vec<&Map<String, Value>> = list
                .events
                .iter()
                .filter(|e| match (last_id, id_of(e)) {
                    (Some(l), Some(i)) => i > l,
                    _ => true,
                })
                .collect();
            if me.is_none() || tick % 10 == 1 {
                if let Some(active_name) = self.fetch::<String>("activeplayername").await {
                    if !active_name.is_empty() {
                        me = Some(active_name);
                    }
                }
            }
            if !fresh.is_empty() || roster.is_empty() || tick % 5 == 1 {
                if let Some(r) = self.fetch::<Vec<Participant>>("playerlist").await {
                    roster = r;
                }
            }
            let mut emitted_kill_in_batch = false;
            for e in fresh {
                if let Some(i) = id_of(e) {
                    last_id = Some(last_id.map_or(i, |l| l.max(i)));
                }
                if e.get("EventName").and_then(Value::as_str) == Some("ChampionKill") {
                    let killer = e.get("KillerName").and_then(Value::as_str);
                    if resolve_riot_player_match(me.as_deref(), killer, &roster).is_some() {
                        emitted_kill_in_batch = true;
                    }
                }
                Self::emit_event(&sink, e, me.as_deref(), &roster, replayed);
            }
            if let Some(p) = me
                .as_deref()
                .and_then(|m| roster.iter().find(|p| p.is(m)))
            {
                let s = (
                    p.scores.kills,
                    p.scores.deaths,
                    p.scores.assists,
                    p.scores.cs,
                    p.level,
                );
                if let Some(prev_s) = last_scores {
                    if s.0 > prev_s.0 && !emitted_kill_in_batch {
                        let delta = s.0 - prev_s.0;
                        sink.emit_detailed(
                            "player.kill",
                            None,
                            Confidence::Confirmed,
                            Some(format!("lol_score_kill:{}", s.0)),
                            json!({
                                "champion": p.champion,
                                "team": p.team,
                                "count": delta,
                                "total": s.0,
                                "by_local": true,
                            }),
                        );
                    }
                }
                if last_scores != Some(s) {
                    last_scores = Some(s);
                    sink.emit(
                        "player_stats",
                        None,
                        json!({
                            "champion": p.champion,
                            "team": p.team,
                            "kills": s.0,
                            "deaths": s.1,
                            "assists": s.2,
                            "cs": s.3,
                            "level": s.4,
                        }),
                    );
                }
            }
        }
    }
}

pub struct RocketLeagueStats {
    addr: SocketAddr,
    state_interval: Duration,
}

impl RocketLeagueStats {
    pub fn new(port: u16) -> Self {
        Self {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            state_interval: Duration::from_millis(250),
        }
    }

    pub fn state_interval(mut self, every: Duration) -> Self {
        self.state_interval = every;
        self
    }

    pub(crate) fn handle(
        &self,
        sink: &EventSink,
        msg: Value,
        last_state: &mut Option<Instant>,
        tracker: &mut RlTracker,
    ) {
        let Some(obj) = msg.as_object() else { return };
        let Some(name) = obj.get("Event").and_then(Value::as_str) else {
            return;
        };

        let raw_data = obj.get("Data").cloned().unwrap_or(Value::Null);
        let data = match raw_data {
            Value::String(s) => {
                if s.trim().is_empty() {
                    Value::Object(Map::new())
                } else {
                    match serde_json::from_str::<Value>(&s) {
                        Ok(parsed) => parsed,
                        Err(_) => {
                            sink.emit(
                                "source.warning",
                                None,
                                json!({ "reason": "unparseable_event_data_string", "event": name }),
                            );
                            return;
                        }
                    }
                }
            }
            other => other,
        };

        let kind = snake_case(name);
        let game_time = data
            .pointer("/Game/TimeSeconds")
            .or_else(|| data.pointer("/TimeSeconds"))
            .or_else(|| data.pointer("/MatchTime"))
            .and_then(Value::as_f64);

        match kind.as_str() {
            "update_state" => {
                for derived in tracker.ingest_update_state(&data) {
                    sink.emit_detailed(
                        derived.kind,
                        game_time,
                        derived.confidence,
                        derived.dedup_key,
                        derived.data,
                    );
                }
                let now = Instant::now();
                if last_state.map_or(false, |t| now.duration_since(t) < self.state_interval) {
                    return;
                }
                *last_state = Some(now);
                sink.emit(kind, game_time, data);
            }
            "statfeed_event" | "stat_event" => {
                let stat_type = text(&data, "/Type");
                let norm_type = snake_case(&stat_type);
                let main_target = data
                    .get("MainTarget")
                    .cloned()
                    .unwrap_or_else(|| json!(text(&data, "/Player")));
                let secondary_target = data.get("SecondaryTarget").cloned().unwrap_or(Value::Null);
                let target_is_local = enriched_target_is_local(tracker, &data);
                let id_known = tracker.has_local_identity();
                let rl_conf = if id_known {
                    Confidence::Confirmed
                } else {
                    Confidence::Inferred
                };
                let mut payload = match data {
                    Value::Object(m) => m,
                    other => {
                        let mut m = Map::new();
                        m.insert("raw".into(), other);
                        m
                    }
                };
                if !id_known {
                    payload.insert("identity_known".into(), json!(false));
                }
                if !stat_type.is_empty() {
                    payload.insert("stat_type_normalized".into(), json!(norm_type));
                }
                payload.insert("main_target".into(), main_target);
                payload.insert("secondary_target".into(), secondary_target);
                payload.insert("by_local".into(), json!(target_is_local));
                let enriched = Value::Object(payload);
                sink.emit_detailed(&kind, game_time, rl_conf, None, enriched.clone());
                if !stat_type.is_empty() {
                    if target_is_local {
                        sink.emit_detailed(
                            format!("statfeed.{norm_type}"),
                            game_time,
                            rl_conf,
                            None,
                            enriched.clone(),
                        );
                        match norm_type.as_str() {
                            "goal" | "aerial_goal" | "backwards_goal" | "bicycle_goal"
                            | "long_goal" | "overtime_goal" | "hoops_swish_goal" | "pool_shot"
                            | "turtle_goal" | "double_tap" => {
                                let bucket = now_ms() / 3_000;
                                let arena_key = tracker.arena_name();
                                sink.emit_detailed(
                                    "sport.goal",
                                    game_time,
                                    rl_conf,
                                    Some(format!("rl_goal:{arena_key}:{bucket}")),
                                    enriched,
                                );
                            }
                            "hat_trick" => {
                                let bucket = now_ms() / 3_000;
                                let arena_key = tracker.arena_name();
                                sink.emit_detailed(
                                    "sport.hat_trick",
                                    game_time,
                                    rl_conf,
                                    Some(format!("rl_hat_trick:{arena_key}:{bucket}")),
                                    enriched,
                                );
                            }
                            "save" | "epic_save" | "savior" => {
                                sink.emit_detailed("sport.epic_save", game_time, rl_conf, None, enriched);
                            }
                            "demolish" | "extermination" => {
                                sink.emit_detailed("statfeed.demolish", game_time, rl_conf, None, enriched);
                            }
                            "mvp" => {
                                sink.emit_detailed("player.mvp", game_time, rl_conf, None, enriched);
                            }
                            _ => {}
                        }
                    } else if norm_type.contains("goal") {
                        let bucket = now_ms() / 3_000;
                        let arena_key = tracker.arena_name();
                        sink.emit_detailed(
                            "sport.goal_conceded",
                            game_time,
                            rl_conf,
                            Some(format!("rl_conceded:{arena_key}:{bucket}")),
                            enriched,
                        );
                    }
                }
            }
            "goal_scored" => {
                let is_local = enriched_target_is_local(tracker, &data);
                let id_known = tracker.has_local_identity();
                let rl_conf = if id_known {
                    Confidence::Confirmed
                } else {
                    Confidence::Inferred
                };
                let mut out_data = data.clone();
                if let Some(obj) = out_data.as_object_mut() {
                    obj.insert("by_local".into(), json!(is_local));
                    if !id_known {
                        obj.insert("identity_known".into(), json!(false));
                    }
                }
                sink.emit(&kind, game_time, out_data.clone());
                let bucket = now_ms() / 3_000;
                let arena_key = tracker.arena_name();
                if is_local {
                    sink.emit_detailed(
                        "sport.goal",
                        game_time,
                        rl_conf,
                        Some(format!("rl_goal:{arena_key}:{bucket}")),
                        out_data,
                    );
                } else {
                    sink.emit_detailed(
                        "sport.goal_conceded",
                        game_time,
                        rl_conf,
                        Some(format!("rl_conceded:{arena_key}:{bucket}")),
                        out_data,
                    );
                }
            }
            "ball_hit" | "boost_pickup" | "countdown_begin" | "round_started" | "podium_start" => {
                sink.emit(kind, game_time, data);
            }
            "match_ended" | "match_destroyed" => {
                tracker.reset();
                sink.emit(&kind, game_time, data.clone());
                if kind == "match_ended" {
                    sink.emit("match.end", game_time, data);
                }
            }
            _ => {
                sink.emit(kind, game_time, data);
            }
        }
    }
}

fn enriched_target_is_local(tracker: &RlTracker, data: &Value) -> bool {
    if let Some(mt) = data.get("MainTarget").or_else(|| data.get("Scorer")) {
        return tracker.is_target_local(mt);
    }
    if let Some(p) = data.get("Player") {
        return tracker.is_target_local(p);
    }
    true
}

pub(crate) fn drain_json_stream(buf: &mut Vec<u8>) -> (Vec<Value>, usize) {
    let mut values = Vec::new();
    let mut dropped_corrupt = 0usize;

    loop {
        let first_non_ws = buf.iter().position(|b| !b.is_ascii_whitespace() && *b != 0);
        match first_non_ws {
            Some(idx) if idx > 0 => {
                buf.drain(..idx);
            }
            None => {
                buf.clear();
                break;
            }
            _ => {}
        }
        if buf.is_empty() {
            break;
        }

        if buf[0] != b'{' && buf[0] != b'[' {
            dropped_corrupt += 1;
            if let Some(next_start) = buf[1..].iter().position(|&b| b == b'{' || b == b'[') {
                buf.drain(..=next_start);
                continue;
            } else {
                buf.clear();
                break;
            }
        }

        let mut stream = serde_json::Deserializer::from_slice(buf).into_iter::<Value>();
        match stream.next() {
            Some(Ok(v)) => {
                let consumed = stream.byte_offset();
                values.push(v);
                buf.drain(..consumed);
            }
            Some(Err(e)) if e.is_eof() => {
                if buf.len() > MAX_BUFFER {
                    dropped_corrupt += 1;
                    if let Some(next_start) = buf[1..].iter().position(|&b| b == b'{') {
                        buf.drain(..=next_start);
                    } else {
                        buf.clear();
                    }
                }
                break;
            }
            Some(Err(_)) => {
                dropped_corrupt += 1;
                if let Some(next_start) = buf[1..].iter().position(|&b| b == b'{') {
                    buf.drain(..=next_start);
                } else {
                    buf.clear();
                    break;
                }
            }
            None => break,
        }
    }

    (values, dropped_corrupt)
}

#[async_trait]
impl EventSource for RocketLeagueStats {
    fn name(&self) -> &str {
        "stats_api"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let hud_sink = sink.clone();
        let hud_cancel = cancel.child_token();
        let hud_task = tokio::spawn(async move {
            run_hud_highlight_loop(
                hud_sink,
                hud_cancel,
                HudGameProfile::RocketLeague,
                &["rocketleague.exe"],
            )
            .await;
        });

        let mut last_state: Option<Instant> = None;
        let mut tracker = RlTracker::default();
        loop {
            let connected = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = hud_task.await;
                    return Ok(());
                },
                r = TcpStream::connect(self.addr) => r,
            };
            let Ok(mut stream) = connected else {
                if !pause(&cancel, Duration::from_secs(1)).await {
                    let _ = hud_task.await;
                    return Ok(());
                }
                continue;
            };
            tracker.reset();
            last_state = None;
            sink.emit("source.connected", None, Value::Null);
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 16 * 1024];
            loop {
                let read_res = tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = hud_task.await;
                        return Ok(());
                    },
                    r = tokio::time::timeout(Duration::from_secs(8), stream.read(&mut chunk)) => r,
                };
                let n = match read_res {
                    Ok(Ok(0)) | Ok(Err(_)) => break,
                    Ok(Ok(n)) => n,
                    Err(_) => {
                        last_state = None;
                        continue;
                    }
                };
                buf.extend_from_slice(&chunk[..n]);
                let (messages, corrupt_count) = drain_json_stream(&mut buf);
                for msg in messages {
                    let ev_name = msg
                        .get("Event")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    self.handle(&sink, msg, &mut last_state, &mut tracker);
                    if ev_name.contains("match_ended") || ev_name.contains("match_destroyed") {
                        last_state = None;
                    }
                }
                if corrupt_count > 0 {
                    sink.emit(
                        "source.warning",
                        None,
                        json!({ "reason": "corrupt_json_frame_skipped", "count": corrupt_count }),
                    );
                }
            }
            last_state = None;
            sink.emit("source.disconnected", None, Value::Null);
            if !pause(&cancel, Duration::from_secs(1)).await {
                let _ = hud_task.await;
                return Ok(());
            }
        }
    }
}

