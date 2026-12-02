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
use crate::games::event_mapping::scalar;
use super::*;

pub struct UnsupportedOfficialLocalSource {
    name: String,
    reason: String,
}

impl UnsupportedOfficialLocalSource {
    pub fn new(name: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            reason: reason.into(),
        }
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }
}

#[async_trait]
impl EventSource for UnsupportedOfficialLocalSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn is_supported(&self) -> bool {
        false
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        sink.emit_detailed(
            "source.unsupported",
            None,
            Confidence::Unavailable,
            Some("unsupported_notice".into()),
            json!({
                "reason": self.reason,
                "supported": false,
            }),
        );
        cancel.cancelled().await;
        Ok(())
    }
}

#[deprecated(
    note = "Passive process detection does not extract game events. Use a real EventSource or UnsupportedOfficialLocalSource."
)]
pub struct Passive;

#[allow(deprecated)]
#[async_trait]
impl EventSource for Passive {
    fn name(&self) -> &str {
        "passive"
    }

    fn is_supported(&self) -> bool {
        false
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        sink.emit_detailed(
            "source.unsupported",
            None,
            Confidence::Unavailable,
            Some("passive_deprecated".into()),
            json!({ "reason": "Passive process watcher does not provide game telemetry" }),
        );
        cancel.cancelled().await;
        Ok(())
    }
}

#[derive(Clone)]
pub struct TailRule {
    pub(crate) kind: String,
    pub(crate) pattern: Regex,
    pub(crate) confidence: Confidence,
}

#[derive(Clone)]
pub struct TailSource {
    name: String,
    path: PathBuf,
    rules: Vec<TailRule>,
    from_start: bool,
    poll: Duration,
}

impl TailSource {
    pub fn new(name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            path: path.into(),
            rules: Vec::new(),
            from_start: false,
            poll: Duration::from_millis(150),
        }
    }

    pub fn rule(self, kind: impl Into<String>, pattern: &str) -> Result<Self, SourceError> {
        self.rule_with_confidence(kind, pattern, Confidence::Confirmed)
    }

    pub fn rule_with_confidence(
        mut self,
        kind: impl Into<String>,
        pattern: &str,
        confidence: Confidence,
    ) -> Result<Self, SourceError> {
        self.rules.push(TailRule {
            kind: kind.into(),
            pattern: Regex::new(pattern)?,
            confidence,
        });
        Ok(self)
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
        &self.path
    }

    pub(crate) fn dispatch(&self, sink: &EventSink, line: &str) {
        if line.len() > MAX_LINE_LEN {
            sink.emit(
                "source.warning",
                None,
                json!({ "reason": "line_exceeded_max_length", "len": line.len() }),
            );
            return;
        }
        for rule in &self.rules {
            let Some(caps) = rule.pattern.captures(line) else {
                continue;
            };
            let mut data = Map::new();
            for name in rule.pattern.capture_names().flatten() {
                if let Some(m) = caps.name(name) {
                    data.insert(name.to_owned(), scalar(m.as_str()));
                }
            }
            data.insert("line".into(), json!(line));
            sink.emit_detailed(
                rule.kind.clone(),
                None,
                rule.confidence,
                None,
                Value::Object(data),
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    pub(crate) created_ms: Option<u128>,
    pub(crate) volume_serial: Option<u32>,
    pub(crate) file_index: Option<u64>,
    pub(crate) head_hash: Option<u64>,
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

impl FileIdentity {
    pub(crate) fn from_meta(meta: &std::fs::Metadata) -> Self {
        let created_ms = meta
            .created()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis());
        Self {
            created_ms,
            volume_serial: None,
            file_index: None,
            head_hash: None,
        }
    }

    pub(crate) fn from_path(path: &Path, meta: &std::fs::Metadata) -> Self {
        let mut base = Self::from_meta(meta);
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows::core::PCWSTR;
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::Storage::FileSystem::{
                CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
                FILE_FLAGS_AND_ATTRIBUTES, FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ,
                FILE_SHARE_WRITE, OPEN_EXISTING,
            };
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            unsafe {
                if let Ok(handle) = CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    FILE_GENERIC_READ.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                ) {
                    let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
                    if GetFileInformationByHandle(handle, &mut info).is_ok() {
                        base.volume_serial = Some(info.dwVolumeSerialNumber);
                        base.file_index = Some(
                            ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64),
                        );
                    }
                    let _ = CloseHandle(handle);
                }
            }
        }
        // Unix equivalent of volume serial + file index: device + inode.
        // Without this the only identity was a head hash, which is unstable
        // while a log is still growing (45 bytes hashed, then 50) and made the
        // tailer treat every append as a rotation and re-read from offset 0.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            base.volume_serial = Some(meta.dev() as u32);
            base.file_index = Some(meta.ino());
        }
        if base.file_index.is_none() {
            if let Ok(mut f) = std::fs::File::open(path) {
                use std::io::Read;
                let mut head = [0u8; 64];
                // read() may return fewer bytes than asked for, and short reads
                // over a growing file made the hash change between polls, which
                // looked like log rotation. Fill the window properly.
                let n = read_full_head(&mut f, &mut head);
                if n > 0 {
                    base.head_hash = Some(fnv1a_64(&head[..n]));
                }
            }
        }
        base
    }
}

/// Fill `buf` as far as the file allows, tolerating short reads.
fn read_full_head(f: &mut std::fs::File, buf: &mut [u8]) -> usize {
    use std::io::Read;
    let mut filled = 0;
    while filled < buf.len() {
        match f.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    filled
}

#[cfg(windows)]
pub async fn open_shared_read(path: &Path) -> std::io::Result<tokio::fs::File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_GENERIC_READ, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .map_err(|e| {
        let hr = e.code().0;
        let win32_code = if ((hr as u32) & 0xFFFF_0000) == 0x8007_0000 {
            (hr as u32 & 0xFFFF) as i32
        } else {
            hr
        };
        std::io::Error::from_raw_os_error(win32_code)
    })?;

    let std_file = unsafe { std::fs::File::from_raw_handle(handle.0) };
    Ok(tokio::fs::File::from_std(std_file))
}

#[cfg(not(windows))]
pub async fn open_shared_read(path: &Path) -> std::io::Result<tokio::fs::File> {
    tokio::fs::File::open(path).await
}

#[async_trait]
impl EventSource for TailSource {
    fn name(&self) -> &str {
        &self.name
    }

    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
        let mut pos: Option<u64> = None;
        let mut id: Option<FileIdentity> = None;
        let mut identity: Option<FileIdentity> = None;
        let mut carry: Vec<u8> = Vec::new();
        let mut discarding_oversized_line = false;
        let mut ticker = interval(self.poll);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = ticker.tick() => {}
            }
            let Ok(meta) = tokio::fs::metadata(&self.path).await else {
                if pos.is_some() {
                    pos = None;
                    identity = None;
                    carry.clear();
                    discarding_oversized_line = false;
                }
                continue;
            };

            let cur_id = FileIdentity::from_path(&self.path, &meta);
            let len = meta.len();

            let rotated_by_id = identity.is_some_and(|prev| prev != cur_id);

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
            let Ok(mut file) = open_shared_read(&self.path).await else {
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
                let text = String::from_utf8_lossy(&raw);
                let line = text.trim_end_matches(&['\r', '\n'][..]);
                if !line.is_empty() {
                    self.dispatch(&sink, line);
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

