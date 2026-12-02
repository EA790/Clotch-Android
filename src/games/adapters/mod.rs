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

pub(crate) fn compile_re(pat: &str) -> Regex {
    match Regex::new(pat) {
        Ok(r) => r,
        Err(_) => match Regex::new("a^") {
            Ok(f) => f,
            Err(_) => unreachable!(),
        },
    }
}

pub(crate) fn snake_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    let mut prev: Option<char> = None;
    for c in s.chars() {
        if c.is_uppercase() && prev.map_or(false, |p| p.is_lowercase() || p.is_ascii_digit()) {
            out.push('_');
        }
        out.extend(c.to_lowercase());
        prev = Some(c);
    }
    out
}

pub(crate) fn scalar(s: &str) -> Value {
    if let Ok(i) = s.parse::<i64>() {
        return json!(i);
    }
    if let Ok(f) = s.parse::<f64>() {
        return json!(f);
    }
    match s {
        "true" | "True" => json!(true),
        "false" | "False" => json!(false),
        _ => json!(s),
    }
}

pub(crate) fn normalize(v: Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(snake_case(&k), normalize(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.into_iter().map(normalize).collect()),
        other => other,
    }
}


pub mod tail_sources;
pub mod official_sources;
pub mod hud_sampler;
pub mod valorant;
pub mod game_sources;

pub use tail_sources::*;
pub use official_sources::*;
pub use hud_sampler::*;
pub use valorant::*;
pub use game_sources::*;

#[cfg(test)]
mod security_hardening_tests {
    use super::*;

    #[test]
    fn test_loopback_url_guard_and_tls_separation() {
        let lol_client = LeagueLiveClient::with_port(2999).unwrap();
        assert_eq!(
            lol_client.endpoint("eventdata"),
            "https://127.0.0.1:2999/liveclientdata/eventdata"
        );
        assert_eq!(
            lol_client.endpoint("/activeplayername"),
            "https://127.0.0.1:2999/liveclientdata/activeplayername"
        );
        assert_eq!(
            lol_client.endpoint("/liveclientdata/playerlist"),
            "https://127.0.0.1:2999/liveclientdata/playerlist"
        );
        assert!(validate_loopback_url("https://127.0.0.1:2999/liveclientdata/allgamedata").is_ok());
        assert!(validate_loopback_url("http://localhost:3000/gsi").is_ok());
        assert!(validate_loopback_url("https://pd.eu.a.pvp.net/name-service/v2/players").is_err());
        assert!(validate_loopback_url("https://192.168.1.10:2999/api").is_err());
        assert!(build_loopback_http_client(Duration::from_millis(500)).is_ok());
        assert!(build_public_http_client(Duration::from_millis(500)).is_ok());
    }

    #[test]
    fn test_local_http_server_security_guards() {
        assert_eq!(
            validate_local_http_headers(
                Some("127.0.0.1:3000"),
                Some("https://evil.example"),
                Some("application/json"),
                3000
            ),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            validate_local_http_headers(
                Some("attacker.dns-rebind.invalid:3000"),
                None,
                Some("application/json"),
                3000
            ),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            validate_local_http_headers(
                Some("127.0.0.1:3000"),
                None,
                Some("text/plain"),
                3000
            ),
            Err(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        );
        assert!(validate_local_http_headers(
            Some("127.0.0.1:3000"),
            None,
            Some("application/json; charset=utf-8"),
            3000
        )
        .is_ok());
        assert!(!constant_time_eq("wrong-token", "secret-token"));
        assert!(constant_time_eq("secret-token", "secret-token"));

        let deep_json = format!("{}{}{}", "[".repeat(40), "1", "]".repeat(40));
        assert!(!check_json_depth(deep_json.as_bytes(), MAX_JSON_NESTING_DEPTH));
        assert!(check_json_depth(br#"{"auth":{"token":"ok"}}"#, MAX_JSON_NESTING_DEPTH));
    }

    #[test]
    fn test_secret_redaction_strips_tokens_and_passwords() {
        let raw = "Riot lockfile password=super_secret_pw_123 Authorization: Bearer eyJhbGciOiJIUzI1NiJ9 token=gsi_tok_987654";
        let scrubbed = redact_secrets(raw, &["super_secret_pw_123", "gsi_tok_987654"]);
        assert!(!scrubbed.contains("super_secret_pw_123"));
        assert!(!scrubbed.contains("gsi_tok_987654"));
        assert!(!scrubbed.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(scrubbed.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn test_tail_lines_with_rotation_and_new_file_after_start() {
        let dir = std::env::temp_dir().join("clotch_tail_rotation_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p1 = dir.join("game1.log");
        let mut pos: Option<u64> = None;
        let mut id: Option<FileIdentity> = None;
        let mut seen = Vec::new();

        tail_lines_with(&p1, &mut pos, &mut id, true, |l| seen.push(l.to_string())).await;
        assert!(seen.is_empty());

        std::fs::write(&p1, "line1\nline2\n").unwrap();
        tail_lines_with(&p1, &mut pos, &mut id, true, |l| seen.push(l.to_string())).await;
        assert_eq!(seen, vec!["line1", "line2"]);

        std::fs::write(&p1, "rot1\n").unwrap();
        tail_lines_with(&p1, &mut pos, &mut id, true, |l| seen.push(l.to_string())).await;
        assert_eq!(seen, vec!["line1", "line2", "rot1"]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
#[cfg(test)]
mod valorant_capability_tests {
    use super::*;
    use crate::tracker::EventReader;

    #[test]
    fn test_valorant_hud_only_warning_emitted_once() {
        VALORANT_HUD_WARNING_EMITTED.store(false, std::sync::atomic::Ordering::SeqCst);
        let bus = EventReader::new(16);
        let mut rx = bus.subscribe();
        let sink = bus.sink("valorant", "test");
        assert!(emit_valorant_hud_only_warning_once(&sink));
        assert!(!emit_valorant_hud_only_warning_once(&sink));
        let ev = rx.try_recv().expect("expected one warning event");
        assert_eq!(ev.kind, "recorder.warning");
        assert_eq!(ev.data["hud_only"], json!(true));
        assert_eq!(ev.data["message"], json!(VALORANT_HUD_ONLY_WARNING));
        assert!(rx.try_recv().is_err());
    }
}
