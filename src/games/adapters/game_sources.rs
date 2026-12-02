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


pub struct Overwatch2Source {
    workshop_dir: PathBuf,
}

impl Default for Overwatch2Source {
    fn default() -> Self {
        Self::new()
    }
}

impl Overwatch2Source {
    pub fn new() -> Self {
        Self {
            workshop_dir: locate_overwatch2_workshop_dir(),
        }
    }
}

impl Overwatch2Source {
    pub fn ingest_chunk(
        &self,
        carry: &mut Vec<u8>,
        chunk: &[u8],
        combat: &mut CombatHighlightTracker,
        allow_auto_kills: bool,
    ) -> Vec<EmittedEvent> {
        let _ = &self.workshop_dir;
        carry.extend_from_slice(chunk);
        let mut out = Vec::new();
        static OW_START_RE: std::sync::OnceLock<Option<Regex>> = std::sync::OnceLock::new();
        static OW_KILL_RE: std::sync::OnceLock<Option<Regex>> = std::sync::OnceLock::new();
        static OW_END_RE: std::sync::OnceLock<Option<Regex>> = std::sync::OnceLock::new();
        let start_re = OW_START_RE
            .get_or_init(|| Regex::new(r"(?i)MATCH_START\s+map=(?P<map>.+)").ok());
        let kill_re = OW_KILL_RE.get_or_init(|| {
            Regex::new(
                r"(?i)(?:KILL|ELIMINATED|FINAL_BLOW)\s+attacker=(?P<attacker>[^;]+);victim=(?P<victim>[^;]+);ability=(?P<ability>.+)",
            )
            .ok()
        });
        let end_re =
            OW_END_RE.get_or_init(|| Regex::new(r"(?i)MATCH_END\s+winner=(?P<winner>.+)").ok());
        while let Some(pos) = carry.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = carry.drain(..=pos).collect();
            let raw_slice = &line_bytes[..line_bytes.len().saturating_sub(1)];
            let line_cow = String::from_utf8_lossy(raw_slice);
            let line = line_cow.trim_end_matches('\r').trim();
            if line.is_empty() {
                continue;
            }
            if let Some(caps) = start_re.as_ref().and_then(|re| re.captures(line)) {
                combat.reset_match();
                combat.in_match = true;
                let map = caps.name("map").map_or("Overwatch Map", |m| m.as_str().trim());
                combat.current_map = map.to_string();
                out.push(EmittedEvent {
                    kind: "match.start".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: None,
                    data: json!({ "map": map, "via": "workshop" }),
                });
            } else if kill_re.as_ref().is_some_and(|re| re.is_match(line)) {
                if allow_auto_kills {
                    let is_hs = line.to_lowercase().contains("headshot") || line.to_lowercase().contains("critical");
                    out.extend(combat.record_kill(is_hs, "log", Instant::now()));
                }
            } else if let Some(caps) = end_re.as_ref().and_then(|re| re.captures(line)) {
                combat.in_match = false;
                let winner = caps.name("winner").map_or("", |m| m.as_str().trim());
                out.push(EmittedEvent {
                    kind: "match.end".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: None,
                    data: json!({ "winner": winner, "via": "workshop" }),
                });
            }
        }
        out
    }
}

#[async_trait]
impl EventSource for Overwatch2Source {
    fn name(&self) -> &str {
        "overwatch2_hybrid"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let hud_sink = sink.clone();
        let hud_cancel = cancel.child_token();
        let hud_task = tokio::spawn(async move {
            run_hud_highlight_loop(
                hud_sink,
                hud_cancel,
                HudGameProfile::Overwatch2,
                &["overwatch.exe"],
            )
            .await;
        });

        let mut active_log: Option<PathBuf> = None;
        let mut pos: u64 = 0;
        let mut carry: Vec<u8> = Vec::new();
        let mut combat = CombatHighlightTracker::default();
        let mut ticker = interval(Duration::from_millis(250));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = hud_task.await;
                    return Ok(());
                }
                _ = ticker.tick() => {}
            }

            if let Some(newest) = newest_file_in_dir(&self.workshop_dir) {
                if active_log.as_ref() != Some(&newest) {
                    pos = tokio::fs::metadata(&newest).await.map(|m| m.len()).unwrap_or(0);
                    carry.clear();
                    active_log = Some(newest);
                }
            }

            let Some(ref path) = active_log else {
                continue;
            };
            let Ok(meta) = tokio::fs::metadata(path).await else {
                continue;
            };
            let len = meta.len();
            if len < pos {
                pos = 0;
                carry.clear();
            }
            if pos >= len {
                continue;
            }
            let Ok(mut file) = open_shared_read(path).await else {
                continue;
            };
            if file.seek(SeekFrom::Start(pos)).await.is_err() {
                continue;
            }
            let to_read = (len - pos).min(128 * 1024);
            let mut buf = Vec::with_capacity(to_read as usize);
            let Ok(n) = file.take(to_read).read_to_end(&mut buf).await else {
                continue;
            };
            if n == 0 {
                continue;
            }
            pos += n as u64;
            for ev in self.ingest_chunk(&mut carry, &buf, &mut combat, true) {
                sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
            }
        }
    }
}

pub(crate) async fn tail_lines_with<F>(
    path: &Path,
    pos: &mut Option<u64>,
    identity: &mut Option<FileIdentity>,
    from_start: bool,
    mut on_line: F,
) where
    F: FnMut(&str),
{
    let Ok(meta) = tokio::fs::metadata(path).await else {
        *pos = None;
        *identity = None;
        return;
    };
    let cur_id = FileIdentity::from_path(path, &meta);
    let rotated = identity
        .as_ref()
        .is_some_and(|prev| *prev != cur_id);
    *identity = Some(cur_id);
    let len = meta.len();
    let start = if rotated {
        0
    } else {
        match *pos {
            None if from_start => 0,
            None => len,
            Some(p) if len < p => 0,
            Some(p) => p,
        }
    };
    if start >= len {
        *pos = Some(len);
        return;
    }
    let Ok(mut file) = open_shared_read(path).await else {
        return;
    };
    if file.seek(SeekFrom::Start(start)).await.is_err() {
        return;
    }
    let to_read = (len - start).min(256 * 1024);
    let mut buf = Vec::with_capacity(to_read as usize);
    let Ok(n) = file.take(to_read).read_to_end(&mut buf).await else {
        return;
    };
    if n == 0 {
        return;
    }
    let consumed = match buf.iter().rposition(|&b| b == b'\n') {
        Some(last_nl) => last_nl + 1,
        None if n >= MAX_LINE_LEN => n,
        None => return,
    };
    *pos = Some(start + consumed as u64);
    let text_chunk = String::from_utf8_lossy(&buf[..consumed]);
    for raw_line in text_chunk.lines() {
        let line = raw_line.trim();
        if !line.is_empty() && line.len() <= MAX_LINE_LEN {
            on_line(line);
        }
    }
}

pub struct CallOfDutySource {
    log_path: Option<PathBuf>,
}

impl Default for CallOfDutySource {
    fn default() -> Self {
        Self::new()
    }
}

impl CallOfDutySource {
    pub fn new() -> Self {
        Self {
            log_path: locate_cod_log_path(),
        }
    }

    pub fn with_log(log_path: impl Into<PathBuf>) -> Self {
        Self {
            log_path: Some(log_path.into()),
        }
    }
}

#[async_trait]
impl EventSource for CallOfDutySource {
    fn name(&self) -> &str {
        "cod_hybrid"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let hud_sink = sink.clone();
        let hud_cancel = cancel.child_token();
        let hud_task = tokio::spawn(async move {
            run_hud_highlight_loop(
                hud_sink,
                hud_cancel,
                HudGameProfile::CallOfDuty,
                crate::tracker::expected_executables_for_game("warzone"),
            )
            .await;
        });

        let mut tracker = CallOfDutyTracker::new();
        let mut active_log = self.log_path.clone();
        let mut pos: Option<u64> = None;
        let mut id: Option<FileIdentity> = None;
        let mut from_start = false;
        let mut ticker = interval(Duration::from_millis(200));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = hud_task.await;
                    return Ok(());
                }
                _ = ticker.tick() => {}
            }

            if self.log_path.is_none() {
                if let Some(found) = locate_cod_log_path() {
                    if active_log.as_ref() != Some(&found) {
                        let was_active = active_log.is_some();
                        active_log = Some(found);
                        pos = None;
                        id = None;
                        from_start = was_active;
                    }
                }
            }
            let Some(ref path) = active_log else {
                continue;
            };
            tail_lines_with(path, &mut pos, &mut id, from_start, |line| {
                for ev in tracker.ingest_line(line) {
                    sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
                }
            })
            .await;
        }
    }
}

pub struct BattlefieldSource;

impl Default for BattlefieldSource {
    fn default() -> Self {
        Self::new()
    }
}

impl BattlefieldSource {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl EventSource for BattlefieldSource {
    fn name(&self) -> &str {
        "battlefield_hybrid"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        run_hud_highlight_loop(
            sink,
            cancel,
            HudGameProfile::Battlefield,
            crate::tracker::expected_executables_for_game("battlefield"),
        )
        .await;
        Ok(())
    }
}

pub struct FortniteSource {
    log_path: PathBuf,
    from_start: bool,
    poll: Duration,
}

impl Default for FortniteSource {
    fn default() -> Self {
        Self::new(
            locate_fortnite_log_path()
                .unwrap_or_else(|| PathBuf::from("FortniteGame/Saved/Logs/FortniteGame.log")),
        )
    }
}

impl FortniteSource {
    pub fn new(log_path: impl Into<PathBuf>) -> Self {
        Self {
            log_path: log_path.into(),
            from_start: false,
            poll: Duration::from_millis(120),
        }
    }

    pub fn from_start(mut self, yes: bool) -> Self {
        self.from_start = yes;
        self
    }
}

#[async_trait]
impl EventSource for FortniteSource {
    fn name(&self) -> &str {
        "fortnite_hybrid"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let hud_sink = sink.clone();
        let hud_cancel = cancel.child_token();
        let hud_task = tokio::spawn(async move {
            run_hud_highlight_loop(
                hud_sink,
                hud_cancel,
                HudGameProfile::Fortnite,
                crate::tracker::expected_executables_for_game("fortnite"),
            )
            .await;
        });

        let mut tracker = FortniteTracker::new();
        let mut pos: Option<u64> = None;
        let mut id: Option<FileIdentity> = None;
        let mut ticker = interval(self.poll);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = hud_task.await;
                    return Ok(());
                }
                _ = ticker.tick() => {}
            }

            tail_lines_with(&self.log_path, &mut pos, &mut id, self.from_start, |line| {
                for ev in tracker.ingest_line(line) {
                    sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
                }
            })
            .await;
        }
    }
}


struct ApexShared {
    port: u16,
    auth_token: Option<String>,
    sink: EventSink,
    tracker: Mutex<ApexTracker>,
}

async fn apex_liveapi_ingest(
    State(shared): State<Arc<ApexShared>>,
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
    if let Some(ref expected_tok) = shared.auth_token {
        let hdr_tok = headers
            .get("x-clotch-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let body_tok = text(&payload, "/auth/token");
        let supplied = if !hdr_tok.is_empty() { hdr_tok } else { body_tok.as_str() };
        if supplied.is_empty() || !constant_time_eq(supplied, expected_tok) {
            return StatusCode::UNAUTHORIZED;
        }
    }
    let events = match shared.tracker.lock() {
        Ok(mut t) => t.ingest_json(&payload),
        Err(p) => p.into_inner().ingest_json(&payload),
    };
    for ev in events {
        shared
            .sink
            .emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
    }
    StatusCode::OK
}

pub struct ApexLegendsSource {
    addr: SocketAddr,
    log_path: Option<PathBuf>,
}

impl Default for ApexLegendsSource {
    fn default() -> Self {
        Self::new(APEX_LIVEAPI_PORT)
    }
}

impl ApexLegendsSource {
    pub fn new(port: u16) -> Self {
        Self {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            log_path: locate_apex_log_path(),
        }
    }

    pub fn with_log(mut self, path: impl Into<PathBuf>) -> Self {
        self.log_path = Some(path.into());
        self
    }
}

#[async_trait]
impl EventSource for ApexLegendsSource {
    fn name(&self) -> &str {
        "apex_liveapi_hybrid"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let hud_sink = sink.clone();
        let hud_cancel = cancel.child_token();
        let hud_task = tokio::spawn(async move {
            run_hud_highlight_loop(
                hud_sink,
                hud_cancel,
                HudGameProfile::ApexLegends,
                &["r5apex.exe", "r5apex_dx12.exe"],
            )
            .await;
        });

        let auth_token = std::env::var("CLOTCH_APEX_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let shared = Arc::new(ApexShared {
            port: self.addr.port(),
            auth_token,
            sink: sink.clone(),
            tracker: Mutex::new(ApexTracker::new()),
        });

        let http_shared = shared.clone();
        let http_cancel = cancel.child_token();
        let addr = self.addr;
        let http_task = tokio::spawn(async move {
            if let Ok(listener) = TcpListener::bind(addr).await {
                loop {
                    tokio::select! {
                        _ = http_cancel.cancelled() => break,
                        res = listener.accept() => {
                            let Ok((stream, _peer)) = res else {
                                break;
                            };
                            let st = http_shared.clone();
                            let c = http_cancel.child_token();
                            tokio::spawn(async move {
                                handle_apex_liveapi_connection(stream, st, c).await;
                            });
                        }
                    }
                }
            }
        });

        let mut active_log = self.log_path.clone();
        let mut pos: Option<u64> = None;
        let mut id: Option<FileIdentity> = None;
        let mut from_start = false;
        let mut ticker = interval(Duration::from_millis(200));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = http_task.await;
                    let _ = hud_task.await;
                    return Ok(());
                }
                _ = ticker.tick() => {}
            }

            if self.log_path.is_none() {
                if let Some(found) = locate_apex_log_path() {
                    if active_log.as_ref() != Some(&found) {
                        let was_active = active_log.is_some();
                        active_log = Some(found);
                        pos = None;
                        id = None;
                        from_start = was_active;
                    }
                }
            }
            if let Some(ref path) = active_log {
                tail_lines_with(path, &mut pos, &mut id, from_start, |line| {
                    let evs = match shared.tracker.lock() {
                        Ok(mut t) => t.ingest_line(line),
                        Err(p) => p.into_inner().ingest_line(line),
                    };
                    for ev in evs {
                        sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
                    }
                })
                .await;
            }
        }
    }
}


fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

fn base64_encode_bytes(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn dispatch_apex_json_bytes(shared: &Arc<ApexShared>, payload: &[u8]) {
    if let Ok(val) = serde_json::from_slice::<Value>(payload) {
        let evs = match shared.tracker.lock() {
            Ok(mut t) => t.ingest_json(&val),
            Err(p) => p.into_inner().ingest_json(&val),
        };
        for ev in evs {
            shared
                .sink
                .emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
        }
    }
}

async fn handle_apex_liveapi_connection(
    mut stream: TcpStream,
    shared: Arc<ApexShared>,
    cancel: CancellationToken,
) {
    use tokio::io::AsyncWriteExt;
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if buf.len() > 32 * 1024 {
            return;
        }
        let n = tokio::select! {
            _ = cancel.cancelled() => return,
            r = stream.read(&mut tmp) => match r {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            }
        };
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };

    let head_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head_str.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");

    let mut host_hdr: Option<String> = None;
    let mut origin_hdr: Option<String> = None;
    let mut content_type_hdr: Option<String> = None;
    let mut content_len: usize = 0;
    let mut upgrade_ws = false;
    let mut ws_key: Option<String> = None;

    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vt = v.trim();
            match kl.as_str() {
                "host" => host_hdr = Some(vt.to_string()),
                "origin" => origin_hdr = Some(vt.to_string()),
                "content-type" => content_type_hdr = Some(vt.to_string()),
                "content-length" => content_len = vt.parse::<usize>().unwrap_or(0),
                "upgrade" if vt.eq_ignore_ascii_case("websocket") => upgrade_ws = true,
                "sec-websocket-key" => ws_key = Some(vt.to_string()),
                _ => {}
            }
        }
    }

    if method.eq_ignore_ascii_case("GET") && upgrade_ws && (path == "/liveapi" || path == "/") {
        let Some(key) = ws_key else {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n").await;
            return;
        };
        let mut accept_in = String::with_capacity(key.len() + 36);
        accept_in.push_str(&key);
        accept_in.push_str("258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        let accept_val = base64_encode_bytes(&sha1_digest(accept_in.as_bytes()));
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept_val}\r\n\r\n"
        );
        if stream.write_all(resp.as_bytes()).await.is_err() {
            return;
        }

        let mut ws_buf = buf[header_end..].to_vec();
        loop {
            while ws_buf.len() < 2 {
                let n = tokio::select! {
                    _ = cancel.cancelled() => return,
                    r = stream.read(&mut tmp) => match r {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    }
                };
                ws_buf.extend_from_slice(&tmp[..n]);
            }
            let opcode = ws_buf[0] & 0x0F;
            let masked = (ws_buf[1] & 0x80) != 0;
            let mut payload_len = (ws_buf[1] & 0x7F) as usize;
            let mut off = 2usize;
            if payload_len == 126 {
                while ws_buf.len() < off + 2 {
                    let Ok(n) = stream.read(&mut tmp).await else { return };
                    if n == 0 { return; }
                    ws_buf.extend_from_slice(&tmp[..n]);
                }
                payload_len = u16::from_be_bytes([ws_buf[off], ws_buf[off + 1]]) as usize;
                off += 2;
            } else if payload_len == 127 {
                while ws_buf.len() < off + 8 {
                    let Ok(n) = stream.read(&mut tmp).await else { return };
                    if n == 0 { return; }
                    ws_buf.extend_from_slice(&tmp[..n]);
                }
                payload_len = u64::from_be_bytes([
                    ws_buf[off], ws_buf[off + 1], ws_buf[off + 2], ws_buf[off + 3],
                    ws_buf[off + 4], ws_buf[off + 5], ws_buf[off + 6], ws_buf[off + 7],
                ]) as usize;
                off += 8;
            }
            if payload_len > MAX_HTTP_BODY {
                return;
            }
            let mask_len = if masked { 4 } else { 0 };
            let total_frame = off + mask_len + payload_len;
            while ws_buf.len() < total_frame {
                let n = tokio::select! {
                    _ = cancel.cancelled() => return,
                    r = stream.read(&mut tmp) => match r {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    }
                };
                ws_buf.extend_from_slice(&tmp[..n]);
            }
            let mut payload = ws_buf[off + mask_len..total_frame].to_vec();
            if masked {
                let mask = [
                    ws_buf[off],
                    ws_buf[off + 1],
                    ws_buf[off + 2],
                    ws_buf[off + 3],
                ];
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
            ws_buf.drain(..total_frame);
            match opcode {
                0x1 | 0x2 => dispatch_apex_json_bytes(&shared, &payload),
                0x8 => return,
                0x9 => {
                    let mut pong = Vec::with_capacity(2 + payload.len().min(125));
                    pong.push(0x8A);
                    let plen = payload.len().min(125);
                    pong.push(plen as u8);
                    pong.extend_from_slice(&payload[..plen]);
                    let _ = stream.write_all(&pong).await;
                }
                _ => {}
            }
        }
    }

    if method.eq_ignore_ascii_case("POST") && (path == "/liveapi" || path == "/") {
        if validate_local_http_headers(
            host_hdr.as_deref(),
            origin_hdr.as_deref(),
            content_type_hdr.as_deref(),
            shared.port,
        )
        .is_err()
        {
            let _ = stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            return;
        }
        if content_len > MAX_HTTP_BODY {
            let _ = stream
                .write_all(b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            return;
        }
        let mut body = buf[header_end..].to_vec();
        while body.len() < content_len {
            let Ok(n) = stream.read(&mut tmp).await else { return };
            if n == 0 { break; }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_len);
        dispatch_apex_json_bytes(&shared, &body);
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    }

    let _ = stream
        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await;
}

pub struct RainbowSixSiegeSource {
    replay_dirs: Vec<PathBuf>,
    log_path: Option<PathBuf>,
}

impl Default for RainbowSixSiegeSource {
    fn default() -> Self {
        Self::new()
    }
}

impl RainbowSixSiegeSource {
    pub fn new() -> Self {
        Self {
            replay_dirs: locate_r6_match_replay_dirs(),
            log_path: None,
        }
    }

    pub fn with_replay_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            replay_dirs: vec![dir.into()],
            log_path: None,
        }
    }
}

#[async_trait]
impl EventSource for RainbowSixSiegeSource {
    fn name(&self) -> &str {
        "r6_siege_hybrid"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let hud_sink = sink.clone();
        let hud_cancel = cancel.child_token();
        let hud_task = tokio::spawn(async move {
            run_hud_highlight_loop(
                hud_sink,
                hud_cancel,
                HudGameProfile::RainbowSixSiege,
                crate::tracker::expected_executables_for_game("rainbow_six_siege"),
            )
            .await;
        });

        let mut tracker = RainbowSixTracker::new();
        let mut seeded_existing_replays = false;
        let mut known_old_rec_files: HashSet<String> = HashSet::new();
        let mut pos: Option<u64> = None;
        let mut id: Option<FileIdentity> = None;
        let mut ticker = interval(Duration::from_millis(500));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = hud_task.await;
                    return Ok(());
                }
                _ = ticker.tick() => {}
            }

            let dirs_clone = self.replay_dirs.clone();
            let known_snapshot = known_old_rec_files.clone();
            let is_seeded = seeded_existing_replays;
            let scanned = tokio::task::spawn_blocking(move || {
                let mut newly_seen_keys: Vec<String> = Vec::new();
                let mut new_rounds: Vec<(String, String, Vec<u8>)> = Vec::new();
                for r_dir in &dirs_clone {
                    if let Ok(entries) = std::fs::read_dir(r_dir) {
                        for entry in entries.flatten() {
                            let path = entry.path();
                            if !path.is_dir() {
                                continue;
                            }
                            let Some(folder_name) = path.file_name().and_then(|s| s.to_str())
                            else {
                                continue;
                            };
                            if !folder_name.starts_with("Match-") {
                                continue;
                            }
                            if let Ok(sub_entries) = std::fs::read_dir(&path) {
                                let mut rec_files: Vec<PathBuf> = sub_entries
                                    .flatten()
                                    .map(|e| e.path())
                                    .filter(|p| {
                                        p.extension()
                                            .and_then(|x| x.to_str())
                                            .map_or(false, |ext| ext.eq_ignore_ascii_case("rec"))
                                    })
                                    .collect();
                                rec_files.sort();
                                for rec_path in rec_files {
                                    let Some(fname) = rec_path.file_name().and_then(|s| s.to_str())
                                    else {
                                        continue;
                                    };
                                    let composite_key = format!("{folder_name}/{fname}");
                                    if !is_seeded {
                                        newly_seen_keys.push(composite_key);
                                        continue;
                                    }
                                    if known_snapshot.contains(&composite_key) {
                                        continue;
                                    }
                                    newly_seen_keys.push(composite_key);
                                    let mut header = vec![0u8; 512];
                                    if let Ok(mut f) = std::fs::File::open(&rec_path) {
                                        use std::io::Read;
                                        let n = f.read(&mut header).unwrap_or(0);
                                        header.truncate(n);
                                    } else {
                                        header.clear();
                                    }
                                    new_rounds.push((
                                        folder_name.to_string(),
                                        fname.to_string(),
                                        header,
                                    ));
                                }
                            }
                        }
                    }
                }
                (newly_seen_keys, new_rounds)
            })
            .await;
            if let Ok((newly_seen_keys, new_rounds)) = scanned {
                for k in newly_seen_keys {
                    known_old_rec_files.insert(k);
                }
                for (folder_name, fname, header) in new_rounds {
                    if tracker
                        .seen_round_files
                        .iter()
                        .any(|s| s.eq_ignore_ascii_case(&fname))
                        && tracker.active_match_folder == folder_name
                    {
                        continue;
                    }
                    for ev in tracker.ingest_replay_round(&folder_name, &fname, &header) {
                        sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
                    }
                }
            }
            seeded_existing_replays = true;

            if let Some(ref path) = self.log_path {
                tail_lines_with(path, &mut pos, &mut id, false, |line| {
                    for ev in tracker.ingest_line(line) {
                        sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
                    }
                })
                .await;
            }
        }
    }
}

pub struct TheFinalsSource {
    log_path: PathBuf,
    from_start: bool,
}

impl Default for TheFinalsSource {
    fn default() -> Self {
        Self::new(
            locate_the_finals_log_path()
                .unwrap_or_else(|| PathBuf::from("Discovery/Saved/Logs/Discovery.log")),
        )
    }
}

impl TheFinalsSource {
    pub fn new(log_path: impl Into<PathBuf>) -> Self {
        Self {
            log_path: log_path.into(),
            from_start: false,
        }
    }

    pub fn from_start(mut self, yes: bool) -> Self {
        self.from_start = yes;
        self
    }
}

#[async_trait]
impl EventSource for TheFinalsSource {
    fn name(&self) -> &str {
        "the_finals_hybrid"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let hud_sink = sink.clone();
        let hud_cancel = cancel.child_token();
        let hud_task = tokio::spawn(async move {
            run_hud_highlight_loop(
                hud_sink,
                hud_cancel,
                HudGameProfile::TheFinals,
                crate::tracker::expected_executables_for_game("the_finals"),
            )
            .await;
        });

        let mut tracker = TheFinalsTracker::new();
        let mut pos: Option<u64> = None;
        let mut id: Option<FileIdentity> = None;
        let mut ticker = interval(Duration::from_millis(150));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = hud_task.await;
                    return Ok(());
                }
                _ = ticker.tick() => {}
            }

            tail_lines_with(&self.log_path, &mut pos, &mut id, self.from_start, |line| {
                for ev in tracker.ingest_line(line) {
                    sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
                }
            })
            .await;
        }
    }
}


pub struct ArcRaidersSource {
    log_path: PathBuf,
    from_start: bool,
}

impl Default for ArcRaidersSource {
    fn default() -> Self {
        Self::new(
            locate_arc_raiders_log_path()
                .unwrap_or_else(|| PathBuf::from("PioneerGame/Saved/Logs/PioneerGame.log")),
        )
    }
}

impl ArcRaidersSource {
    pub fn new(log_path: impl Into<PathBuf>) -> Self {
        Self {
            log_path: log_path.into(),
            from_start: false,
        }
    }

    pub fn from_start(mut self, yes: bool) -> Self {
        self.from_start = yes;
        self
    }
}

#[async_trait]
impl EventSource for ArcRaidersSource {
    fn name(&self) -> &str {
        "arc_raiders_hybrid"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let hud_sink = sink.clone();
        let hud_cancel = cancel.child_token();
        let hud_task = tokio::spawn(async move {
            run_hud_highlight_loop(
                hud_sink,
                hud_cancel,
                HudGameProfile::ArcRaiders,
                crate::tracker::expected_executables_for_game("arc_raiders"),
            )
            .await;
        });

        let mut tracker = ArcRaidersTracker::new();
        let mut pos: Option<u64> = None;
        let mut id: Option<FileIdentity> = None;
        let mut ticker = interval(Duration::from_millis(150));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = hud_task.await;
                    return Ok(());
                }
                _ = ticker.tick() => {}
            }

            tail_lines_with(&self.log_path, &mut pos, &mut id, self.from_start, |line| {
                for ev in tracker.ingest_line(line) {
                    sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
                }
            })
            .await;
        }
    }
}


pub struct MarvelRivalsSource {
    log_path: PathBuf,
    from_start: bool,
}

impl Default for MarvelRivalsSource {
    fn default() -> Self {
        Self::new(
            locate_marvel_rivals_log_path()
                .unwrap_or_else(|| PathBuf::from("Marvel/Saved/Logs/Marvel.log")),
        )
    }
}

impl MarvelRivalsSource {
    pub fn new(log_path: impl Into<PathBuf>) -> Self {
        Self {
            log_path: log_path.into(),
            from_start: false,
        }
    }

    pub fn from_start(mut self, yes: bool) -> Self {
        self.from_start = yes;
        self
    }
}

#[async_trait]
impl EventSource for MarvelRivalsSource {
    fn name(&self) -> &str {
        "marvel_rivals_hybrid"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let hud_sink = sink.clone();
        let hud_cancel = cancel.child_token();
        let hud_task = tokio::spawn(async move {
            run_hud_highlight_loop(
                hud_sink,
                hud_cancel,
                HudGameProfile::MarvelRivals,
                crate::tracker::expected_executables_for_game("marvel_rivals"),
            )
            .await;
        });

        let mut tracker = MarvelRivalsTracker::new();
        let mut pos: Option<u64> = None;
        let mut id: Option<FileIdentity> = None;
        let mut ticker = interval(Duration::from_millis(150));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = hud_task.await;
                    return Ok(());
                }
                _ = ticker.tick() => {}
            }

            tail_lines_with(&self.log_path, &mut pos, &mut id, self.from_start, |line| {
                for ev in tracker.ingest_line(line) {
                    sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
                }
            })
            .await;
        }
    }
}


pub struct EaSportsFc26Source {
    log_path: PathBuf,
    from_start: bool,
}

impl Default for EaSportsFc26Source {
    fn default() -> Self {
        Self::new(
            locate_fc26_log_path()
                .unwrap_or_else(|| PathBuf::from("EA SPORTS FC 26/logs/fc26_telemetry.log")),
        )
    }
}

impl EaSportsFc26Source {
    pub fn new(log_path: impl Into<PathBuf>) -> Self {
        Self {
            log_path: log_path.into(),
            from_start: false,
        }
    }

    pub fn from_start(mut self, yes: bool) -> Self {
        self.from_start = yes;
        self
    }
}

#[async_trait]
impl EventSource for EaSportsFc26Source {
    fn name(&self) -> &str {
        "fc26_hybrid"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let hud_sink = sink.clone();
        let hud_cancel = cancel.child_token();
        let hud_task = tokio::spawn(async move {
            run_hud_highlight_loop(
                hud_sink,
                hud_cancel,
                HudGameProfile::EaSportsFc,
                FC26_EXECUTABLES,
            )
            .await;
        });

        let mut tracker = FootballTracker::new(FootballTitle::Fc26);
        let mut pos: Option<u64> = None;
        let mut id: Option<FileIdentity> = None;
        let mut ticker = interval(Duration::from_millis(180));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = hud_task.await;
                    return Ok(());
                }
                _ = ticker.tick() => {}
            }

            tail_lines_with(&self.log_path, &mut pos, &mut id, self.from_start, |line| {
                for ev in tracker.ingest_line(line) {
                    sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
                }
            })
            .await;
        }
    }
}


pub struct EaSportsFc27Source {
    log_path: PathBuf,
    from_start: bool,
}

impl Default for EaSportsFc27Source {
    fn default() -> Self {
        Self::new(
            locate_fc27_log_path()
                .unwrap_or_else(|| PathBuf::from("EA SPORTS FC 27/logs/fc27_telemetry.log")),
        )
    }
}

impl EaSportsFc27Source {
    pub fn new(log_path: impl Into<PathBuf>) -> Self {
        Self {
            log_path: log_path.into(),
            from_start: false,
        }
    }

    pub fn from_start(mut self, yes: bool) -> Self {
        self.from_start = yes;
        self
    }
}

#[async_trait]
impl EventSource for EaSportsFc27Source {
    fn name(&self) -> &str {
        "fc27_hybrid"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let hud_sink = sink.clone();
        let hud_cancel = cancel.child_token();
        let hud_task = tokio::spawn(async move {
            run_hud_highlight_loop(
                hud_sink,
                hud_cancel,
                HudGameProfile::EaSportsFc,
                FC27_EXECUTABLES,
            )
            .await;
        });

        let mut tracker = FootballTracker::new(FootballTitle::Fc27);
        let mut pos: Option<u64> = None;
        let mut id: Option<FileIdentity> = None;
        let mut ticker = interval(Duration::from_millis(180));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = hud_task.await;
                    return Ok(());
                }
                _ = ticker.tick() => {}
            }

            tail_lines_with(&self.log_path, &mut pos, &mut id, self.from_start, |line| {
                for ev in tracker.ingest_line(line) {
                    sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
                }
            })
            .await;
        }
    }
}


pub struct EFootballSource {
    log_path: PathBuf,
    from_start: bool,
}

impl Default for EFootballSource {
    fn default() -> Self {
        Self::new(
            locate_efootball_log_path()
                .unwrap_or_else(|| PathBuf::from("eFootball/Saved/Logs/eFootball.log")),
        )
    }
}

impl EFootballSource {
    pub fn new(log_path: impl Into<PathBuf>) -> Self {
        Self {
            log_path: log_path.into(),
            from_start: false,
        }
    }

    pub fn from_start(mut self, yes: bool) -> Self {
        self.from_start = yes;
        self
    }
}

#[async_trait]
impl EventSource for EFootballSource {
    fn name(&self) -> &str {
        "efootball_hybrid"
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let hud_sink = sink.clone();
        let hud_cancel = cancel.child_token();
        let hud_task = tokio::spawn(async move {
            run_hud_highlight_loop(
                hud_sink,
                hud_cancel,
                HudGameProfile::EFootball,
                EFOOTBALL_EXECUTABLES,
            )
            .await;
        });

        let mut tracker = FootballTracker::new(FootballTitle::EFootball);
        let mut pos: Option<u64> = None;
        let mut id: Option<FileIdentity> = None;
        let mut ticker = interval(Duration::from_millis(180));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = hud_task.await;
                    return Ok(());
                }
                _ = ticker.tick() => {}
            }

            tail_lines_with(&self.log_path, &mut pos, &mut id, self.from_start, |line| {
                for ev in tracker.ingest_line(line) {
                    sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
                }
            })
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn log_tail_sources_default_from_start_false_and_skip_backlog() {
        assert!(!TheFinalsSource::new("a.log").from_start);
        assert!(TheFinalsSource::new("a.log").from_start(true).from_start);
        assert!(!ArcRaidersSource::new("a.log").from_start);
        assert!(ArcRaidersSource::new("a.log").from_start(true).from_start);
        assert!(!MarvelRivalsSource::new("a.log").from_start);
        assert!(MarvelRivalsSource::new("a.log").from_start(true).from_start);
        assert!(!EaSportsFc26Source::new("a.log").from_start);
        assert!(EaSportsFc26Source::new("a.log").from_start(true).from_start);
        assert!(!EaSportsFc27Source::new("a.log").from_start);
        assert!(EaSportsFc27Source::new("a.log").from_start(true).from_start);
        assert!(!EFootballSource::new("a.log").from_start);
        assert!(EFootballSource::new("a.log").from_start(true).from_start);

        let dir = std::env::temp_dir().join(format!("heavi_tail_no_backlog_{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let log_path = dir.join("game.log");
        std::fs::write(&log_path, "LogDiscovery: PlayerEliminated OldMatch\n").unwrap();
        let mut pos: Option<u64> = None;
        let mut id: Option<FileIdentity> = None;
        let mut seen = Vec::new();
        tail_lines_with(&log_path, &mut pos, &mut id, false, |line| {
            seen.push(line.to_string());
        })
        .await;
        assert!(seen.is_empty());
        let mut f = std::fs::OpenOptions::new().append(true).open(&log_path).unwrap();
        use std::io::Write;
        writeln!(f, "LogDiscovery: PlayerEliminated NewKill").unwrap();
        tail_lines_with(&log_path, &mut pos, &mut id, false, |line| {
            seen.push(line.to_string());
        })
        .await;
        assert_eq!(seen, vec!["LogDiscovery: PlayerEliminated NewKill".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}




