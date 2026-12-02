#![allow(dead_code, unused_imports)]
use std::fmt;
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};
use crate::integrations::discord;
pub use crate::recorder::{
    list_input_devices, parse_duration_secs, parse_resolution_pair, AudioMode, CapturePolicy,
    Container, DiscordCompressOptions, Fps, Keybind, KeybindsConfig, Quality, RecorderConfig,
    StorageConfig, StorageMode, SystemHardwareProfile, DEFAULT_DISCORD_TARGET_MB,
};


pub const MIN_PROCESS_LOOPBACK_WINDOWS_BUILD: u32 = 19041;
pub const PRIVACY_SETTING_PATH: &str = "Settings -> Privacy -> Share anonymous stats";
pub static CONFIG_IO_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioTrackRole {
    MasterMix,
    Game,
    Discord,
    Microphone,
    OtherApps,
}

impl AudioTrackRole {
    pub fn from_audio_index(idx: usize) -> Self {
        match idx {
            0 => Self::MasterMix,
            1 => Self::Game,
            2 => Self::Discord,
            3 => Self::Microphone,
            _ => Self::OtherApps,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::MasterMix => "Master Mix",
            Self::Game => "Game Audio",
            Self::Discord => "Discord / Voice Chat",
            Self::Microphone => "Microphone",
            Self::OtherApps => "Other Apps",
        }
    }

    pub fn short_suffix(self) -> &'static str {
        match self {
            Self::MasterMix => "master",
            Self::Game => "game",
            Self::Discord => "discord",
            Self::Microphone => "mic",
            Self::OtherApps => "other",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        let low = raw.trim().to_lowercase();
        match low.as_str() {
            "master" | "mix" | "master_mix" | "all" | "master mix" | "full mix" => {
                Some(Self::MasterMix)
            }
            "game" | "gameplay" | "game_audio" | "game audio" | "game / system" => {
                Some(Self::Game)
            }
            "discord" | "voice" | "chat" | "comms" | "discord / voice chat" => Some(Self::Discord),
            "mic" | "microphone" => Some(Self::Microphone),
            "other" | "apps" | "other_apps" | "other apps" | "browser" | "music" | "spotify" => {
                Some(Self::OtherApps)
            }
            _ => {
                if low.contains("master") || low == "full mix" {
                    Some(Self::MasterMix)
                } else if low.contains("discord") || low.contains("voice") || low.contains("comms")
                {
                    Some(Self::Discord)
                } else if !low.contains("microsoft")
                    && (low.contains("microphone") || low == "mic" || low.starts_with("mic_"))
                {
                    Some(Self::Microphone)
                } else if (low.contains("game") && !low.contains("gamebar"))
                    || low.contains("valorant")
                    || low.contains("cs2")
                    || low.contains("counter-strike")
                    || low.contains("counter_strike")
                    || low.contains("overwatch")
                    || low.contains("apex")
                    || low.contains("fortnite")
                    || low.contains("warzone")
                    || low.contains("call of duty")
                    || low.contains("call_of_duty")
                    || low.contains("battlefield")
                    || low.contains("dota")
                    || low.contains("league")
                    || low.contains("rocket")
                    || low.contains("rainbow")
                    || low.contains("finals")
                    || low.contains("rivals")
                    || low.contains("minecraft")
                    || low.contains("efootball")
                    || low.contains("fc26")
                    || low.contains("fc27")
                    || low.contains("pubg")
                {
                    Some(Self::Game)
                } else if low.contains("other")
                    || low.contains("spotify")
                    || low.contains("music")
                    || low.contains("chrome")
                    || low.contains("browser")
                    || low.contains("brave")
                    || low.contains("edge")
                    || low.contains("firefox")
                {
                    Some(Self::OtherApps)
                } else {
                    None
                }
            }
        }
    }

    pub fn from_label_or_index(
        audio_index: usize,
        label: Option<&str>,
        stem_id: Option<&str>,
    ) -> Self {
        if audio_index == 0 {
            return Self::MasterMix;
        }
        if let Some(id_str) = stem_id {
            if let Some(role) = Self::parse_str(id_str) {
                if role != Self::MasterMix {
                    return role;
                }
            }
        }
        if let Some(lbl_str) = label {
            if let Some(role) = Self::parse_str(lbl_str) {
                if role != Self::MasterMix {
                    return role;
                }
            }
        }
        let has_custom_label = label
            .map(|s| {
                let l = s.trim().to_lowercase();
                !l.is_empty() && !l.starts_with("track ") && l != "master" && l != "full mix"
            })
            .unwrap_or(false)
            || stem_id
                .map(|s| {
                    let l = s.trim().to_lowercase();
                    !l.is_empty() && !l.starts_with("track_") && l != "master"
                })
                .unwrap_or(false);
        if has_custom_label {
            if audio_index == 1 {
                return Self::Game;
            }
            return Self::OtherApps;
        }
        Self::from_audio_index(audio_index)
    }
}

pub const CURRENT_CONFIG_SCHEMA_VERSION: u32 = 2;
pub const DEFAULT_STEM_IDLE_TIMEOUT_SECS: u64 = 15;
pub const MAX_DYNAMIC_APP_STEMS: usize = 6;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StemCapabilityStatus {
    Available,
    DisabledByConfig,
    DisabledAudioNone,
    UnavailableOsBuild { build: u32 },
    ActivationFailed { detail: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    Io(String),
    Parse(String),
    InvalidValue(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "config io error: {e}"),
            Self::Parse(e) => write!(f, "config parse error: {e}"),
            Self::InvalidValue(e) => write!(f, "config invalid value: {e}"),
        }
    }
}

impl std::error::Error for ConfigError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SettingsError {
    UnknownSettingPath { path: String, message: String },
    InvalidValue { path: String, value: String, message: String },
    PersistenceFailed { message: String },
}

impl SettingsError {
    pub fn user_message(&self) -> &str {
        match self {
            Self::UnknownSettingPath { message, .. }
            | Self::InvalidValue { message, .. }
            | Self::PersistenceFailed { message } => message.as_str(),
        }
    }
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.user_message())
    }
}

impl std::error::Error for SettingsError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivacySettings {
    pub setting_path: String,
    pub share_anonymous_stats: bool,
}

impl Default for PrivacySettings {
    fn default() -> Self {
        Self {
            setting_path: PRIVACY_SETTING_PATH.to_string(),
            share_anonymous_stats: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureSettings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub quality: String,
    pub container: String,
    pub capture_policy: String,
    #[serde(default = "default_auto_clip_visual_detection")]
    pub auto_clip_visual_detection: bool,
    pub buffer_duration_secs: u64,
    pub direct_clip_duration_secs: u64,
    pub pre_roll_secs: u64,
    pub post_roll_secs: u64,
    pub min_free_gb: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioSettings {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub mode: String,
    pub bitrate_kbps: u32,
    pub mic_device: String,
    pub mic_muted: bool,
    pub separate_audio_tracks: bool,
    pub music_apps: Vec<String>,
}

fn default_schema_version() -> u32 {
    CURRENT_CONFIG_SCHEMA_VERSION
}

fn default_auto_clip_visual_detection() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub capture: CaptureSettings,
    pub audio: AudioSettings,
    pub keybinds: KeybindsConfig,
    pub discord_rich_presence: bool,
    pub privacy: PrivacySettings,
}

pub fn effective_separate_audio_tracks(
    schema_version: u32,
    separate_audio_tracks: bool,
) -> bool {
    if schema_version < CURRENT_CONFIG_SCHEMA_VERSION {
        true
    } else {
        separate_audio_tracks
    }
}

pub fn evaluate_stem_capability_status(
    cfg: &RecorderConfig,
    os_build: u32,
    runtime_failure: Option<&str>,
) -> StemCapabilityStatus {
    if cfg.audio == AudioMode::None {
        return StemCapabilityStatus::DisabledAudioNone;
    }
    let eff = effective_separate_audio_tracks(
        cfg.schema_version,
        cfg.separate_audio_tracks,
    );
    if !eff {
        return StemCapabilityStatus::DisabledByConfig;
    }
    if os_build > 0 && os_build < MIN_PROCESS_LOOPBACK_WINDOWS_BUILD {
        return StemCapabilityStatus::UnavailableOsBuild { build: os_build };
    }
    if let Some(err) = runtime_failure {
        if !err.trim().is_empty() {
            return StemCapabilityStatus::ActivationFailed {
                detail: err.trim().to_string(),
            };
        }
    }
    StemCapabilityStatus::Available
}

pub fn stem_unavailable_reason(status: StemCapabilityStatus) -> Option<String> {
    match status {
        StemCapabilityStatus::Available => None,
        StemCapabilityStatus::DisabledByConfig => {
            Some("stems disabled in configuration".to_string())
        }
        StemCapabilityStatus::DisabledAudioNone => {
            Some("stems disabled: audio capture is set to None".to_string())
        }
        StemCapabilityStatus::UnavailableOsBuild { build } => Some(format!(
            "stems unavailable: Windows build 19041+ required (detected {build})"
        )),
        StemCapabilityStatus::ActivationFailed { detail } => {
            if detail.is_empty() {
                Some("stems unavailable: process loopback activation failed".to_string())
            } else {
                Some(format!("stems unavailable: {detail}"))
            }
        }
    }
}

pub fn format_audio_tracks_banner(
    effective_stems: bool,
    reason_opt: Option<&str>,
) -> String {
    if effective_stems {
        "Multi-Track Dynamic Stem Separation (Master + Mic + Dynamic App Stems)".to_string()
    } else if let Some(r) = reason_opt {
        format!("Single Master Track ({r})")
    } else {
        "Single Master Track".to_string()
    }
}

pub fn migrate_legacy_config_str(
    content: &str,
) -> (String, bool, u32) {
    let mut schema_found = false;
    let mut parsed_schema = 1u32;
    let mut raw_separate = true;
    let mut separate_found = false;
    let mut lines = Vec::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with(';')
            || trimmed.starts_with('[')
        {
            lines.push(line.to_string());
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim().to_lowercase();
            let val = v.trim().trim_matches('"').trim_matches('\'').trim();
            if key == "schema_version" {
                schema_found = true;
                if let Ok(num) = val.parse::<u32>() {
                    parsed_schema = num;
                }
            } else if key == "separate_audio_tracks"
                || key == "multi_track_audio"
                || key == "split_audio_tracks"
            {
                separate_found = true;
                raw_separate = !matches!(val.to_lowercase().as_str(), "false" | "0" | "no" | "off");
            }
        }
        lines.push(line.to_string());
    }

    let effective = effective_separate_audio_tracks(parsed_schema, raw_separate);

    if !schema_found || parsed_schema < CURRENT_CONFIG_SCHEMA_VERSION {
        let mut rewritten = Vec::new();
        let mut replaced_schema = false;
        let mut replaced_separate = false;

        for line in lines {
            let trimmed = line.trim();
            if let Some((k, _)) = trimmed.split_once('=') {
                let key = k.trim().to_lowercase();
                if key == "schema_version" {
                    rewritten.push(format!("schema_version = {CURRENT_CONFIG_SCHEMA_VERSION}"));
                    replaced_schema = true;
                    continue;
                }
                if key == "separate_audio_tracks"
                    || key == "multi_track_audio"
                    || key == "split_audio_tracks"
                {
                    rewritten.push(format!("separate_audio_tracks = {effective}"));
                    replaced_separate = true;
                    continue;
                }
                if matches!(key.as_str(), "low_end_mode" | "eco_mode" | "potato_mode") {
                    continue;
                }
            }
            rewritten.push(line);
        }

        if !replaced_schema {
            rewritten.push(format!("schema_version = {CURRENT_CONFIG_SCHEMA_VERSION}"));
        }
        if !replaced_separate {
            rewritten.push(format!("separate_audio_tracks = {effective}"));
        }

        let mut joined = rewritten.join("\n");
        if !joined.ends_with('\n') {
            joined.push('\n');
        }
        (joined, effective, CURRENT_CONFIG_SCHEMA_VERSION)
    } else {
        let mut joined = lines.join("\n");
        if !joined.ends_with('\n') {
            joined.push('\n');
        }
        (joined, effective, parsed_schema)
    }
}

impl AppSettings {
    pub fn from_recorder_config(cfg: &RecorderConfig) -> Self {
        let quality = match cfg.quality {
            Quality::Low => "low",
            Quality::Medium => "medium",
            Quality::High => "high",
            Quality::Lossless => "lossless",
        }
        .to_string();

        let mode = match cfg.audio {
            AudioMode::None => "none",
            AudioMode::SystemOnly => "system_only",
            AudioMode::MicOnly => "mic_only",
            AudioMode::Both => "both",
        }
        .to_string();

        let mic_device = cfg
            .mic_device
            .clone()
            .unwrap_or_else(|| "default".to_string());

        let eff_separate = effective_separate_audio_tracks(
            cfg.schema_version,
            cfg.separate_audio_tracks,
        );

        Self {
            schema_version: cfg.schema_version,
            capture: CaptureSettings {
                width: cfg.width,
                height: cfg.height,
                fps: cfg.fps.as_u32(),
                quality,
                container: cfg.container.extension().to_uppercase(),
                capture_policy: cfg.capture_policy.as_str().to_string(),
                auto_clip_visual_detection: cfg.auto_clip_visual_detection,
                buffer_duration_secs: cfg.buffer_duration_secs,
                direct_clip_duration_secs: cfg.direct_clip_duration_secs,
                pre_roll_secs: cfg.pre_roll_secs,
                post_roll_secs: cfg.post_roll_secs,
                min_free_gb: cfg.storage.min_free_gb,
            },
            audio: AudioSettings {
                schema_version: cfg.schema_version,
                mode,
                bitrate_kbps: cfg.audio_bitrate_kbps,
                mic_device,
                mic_muted: cfg.mic_muted,
                separate_audio_tracks: eff_separate,
                music_apps: cfg.music_apps.clone(),
            },
            keybinds: cfg.keybinds.clone(),
            discord_rich_presence: discord::is_discord_rpc_enabled(),
            privacy: PrivacySettings {
                setting_path: PRIVACY_SETTING_PATH.to_string(),
                share_anonymous_stats: cfg.share_anonymous_stats,
            },
        }
    }
}


const CLPK_MAGIC: &[u8; 4] = b"CLPK";

pub fn clotch_pack_compress(input: &[u8]) -> Vec<u8> {
    let n = input.len();
    let mut out = Vec::with_capacity(12 + n / 2);
    out.extend_from_slice(CLPK_MAGIC);
    out.extend_from_slice(&(n as u32).to_le_bytes());

    let mut pos = 0usize;
    let mut lit_start = 0usize;

    let flush_literals = |out_buf: &mut Vec<u8>, slice: &[u8]| {
        let mut idx = 0usize;
        while idx < slice.len() {
            let chunk = (slice.len() - idx).min(127);
            out_buf.push(chunk as u8);
            out_buf.extend_from_slice(&slice[idx..idx + chunk]);
            idx += chunk;
        }
    };

    while pos < n {
        let max_len = (n - pos).min(130);
        let mut best_off = 0usize;
        let mut best_len = 0usize;

        if max_len >= 4 && pos > 0 {
            let win_start = pos.saturating_sub(2047);
            let needle = &input[pos..pos + 4];
            let mut scan = pos;
            let mut steps = 0usize;
            while scan > win_start && steps < 96 {
                scan -= 1;
                steps += 1;
                if &input[scan..scan + 4] == needle {
                    let mut m_len = 4usize;
                    while m_len < max_len && input[scan + m_len] == input[pos + m_len] {
                        m_len += 1;
                    }
                    if m_len > best_len {
                        best_len = m_len;
                        best_off = pos - scan;
                        if best_len >= 64 {
                            break;
                        }
                    }
                }
            }
        }

        if best_len >= 4 {
            if pos > lit_start {
                flush_literals(&mut out, &input[lit_start..pos]);
            }
            let len_code = (best_len - 4).min(63) as u8;
            let off_hi = ((best_off >> 8) & 0x07) as u8;
            let off_lo = (best_off & 0xFF) as u8;
            let token = 0x80 | (off_hi << 4) | (len_code & 0x0F);
            let extra_len = (len_code >> 4) & 0x03;
            out.push(token);
            out.push(off_lo);
            out.push(extra_len);
            pos += (len_code as usize) + 4;
            lit_start = pos;
        } else {
            pos += 1;
        }
    }

    if lit_start < n {
        flush_literals(&mut out, &input[lit_start..n]);
    }
    out
}

pub fn clotch_pack_decompress(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 8 || &data[0..4] != CLPK_MAGIC {
        return None;
    }
    let mut len_bytes = [0u8; 4];
    len_bytes.copy_from_slice(&data[4..8]);
    let expected_len = u32::from_le_bytes(len_bytes) as usize;
    if expected_len > 128 * 1024 * 1024 {
        return None;
    }
    let mut out = Vec::with_capacity(expected_len);
    let mut i = 8usize;
    while i < data.len() {
        let tag = data[i];
        i += 1;
        if (tag & 0x80) == 0 {
            let lit_len = (tag & 0x7F) as usize;
            if i + lit_len > data.len() {
                return None;
            }
            out.extend_from_slice(&data[i..i + lit_len]);
            i += lit_len;
        } else {
            if i + 2 > data.len() {
                return None;
            }
            let off_lo = data[i] as usize;
            let extra_len = (data[i + 1] & 0x03) as usize;
            i += 2;
            let off_hi = ((tag >> 4) & 0x07) as usize;
            let offset = (off_hi << 8) | off_lo;
            let len_low = (tag & 0x0F) as usize;
            let match_len = ((extra_len << 4) | len_low) + 4;
            if offset == 0 || offset > out.len() {
                return None;
            }
            let start_idx = out.len() - offset;
            for k in 0..match_len {
                let b = out[start_idx + k];
                out.push(b);
            }
        }
    }
    if out.len() == expected_len {
        Some(out)
    } else {
        None
    }
}

pub fn write_compressed_app_data(path: &Path, plain_utf8: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let packed = clotch_pack_compress(plain_utf8.as_bytes());
    let tmp = path.with_extension("cbin.tmp");
    std::fs::write(&tmp, &packed)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::write(path, &packed);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

pub fn read_compressed_app_data(path: &Path) -> Option<String> {
    let raw = std::fs::read(path).ok()?;
    if raw.starts_with(CLPK_MAGIC) {
        let unpacked = clotch_pack_decompress(&raw)?;
        String::from_utf8(unpacked).ok()
    } else {
        String::from_utf8(raw).ok()
    }
}

pub fn resolve_unified_app_data_root() -> PathBuf {
    if let Ok(custom) = std::env::var("CLOTCH_DATA_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            let _ = std::fs::create_dir_all(&p);
            return p;
        }
    }
    #[cfg(test)]
    {
        let p = std::env::temp_dir()
            .join("clotch_unit_tests")
            .join(format!("app_data_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&p);
        return p;
    }
    #[cfg(not(test))]
    {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(exe_dir) = exe.parent() {
                if exe_dir.join("portable.flag").is_file() {
                    let p = exe_dir.join("ClotchData");
                    let _ = std::fs::create_dir_all(&p);
                    return p;
                }
            }
        }
        if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
            let p = PathBuf::from(local_appdata).join("Clotch");
            let _ = std::fs::create_dir_all(&p);
            return p;
        }
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let p = PathBuf::from(appdata).join("Clotch");
            let _ = std::fs::create_dir_all(&p);
            return p;
        }
        let fallback = std::env::temp_dir().join("Clotch");
        let _ = std::fs::create_dir_all(&fallback);
        fallback
    }
}

pub fn unified_app_root_dir() -> PathBuf {
    resolve_unified_app_data_root()
}

pub fn unified_config_dir() -> PathBuf {
    let p = resolve_unified_app_data_root().join("config");
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn unified_data_dir() -> PathBuf {
    let p = resolve_unified_app_data_root().join("data");
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn unified_cache_dir() -> PathBuf {
    let p = resolve_unified_app_data_root().join("cache");
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn unified_logs_dir() -> PathBuf {
    let p = resolve_unified_app_data_root().join("logs");
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn unified_projects_dir() -> PathBuf {
    let p = resolve_unified_app_data_root().join("projects");
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn unified_config_file() -> PathBuf {
    unified_config_dir().join("clotch_config.toml")
}

pub fn root_compat_config_file() -> PathBuf {
    resolve_unified_app_data_root().join("clotch_config.toml")
}

pub fn sync_unified_config_mirrors(primary_content: &str) {
    let u_cfg = unified_config_file();
    let r_cfg = root_compat_config_file();
    let _ = std::fs::write(&u_cfg, primary_content);
    let _ = std::fs::write(&r_cfg, primary_content);
    #[cfg(not(test))]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let appdata_dir = PathBuf::from(appdata).join("Clotch");
        if appdata_dir.exists() {
            let _ = std::fs::write(appdata_dir.join("clotch_config.toml"), primary_content);
        }
    }
}

pub fn migrate_all_legacy_app_files() {
    let root = resolve_unified_app_data_root();
    let _ = unified_config_dir();
    let _ = unified_data_dir();
    let _ = unified_cache_dir();
    let _ = unified_logs_dir();
    let _ = unified_projects_dir();

    let canonical_cfg = unified_config_file();
    let root_cfg = root_compat_config_file();
    if !canonical_cfg.exists() {
        let mut legacy_candidates = Vec::new();
        if root_cfg.is_file() {
            legacy_candidates.push(root_cfg.clone());
        }
        if let Some(appdata) = std::env::var_os("APPDATA") {
            legacy_candidates.push(PathBuf::from(appdata).join("Clotch").join("clotch_config.toml"));
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                legacy_candidates.push(dir.join("clotch_config.toml"));
            }
        }
        for cand in legacy_candidates {
            if cand.is_file() {
                if let Ok(txt) = std::fs::read_to_string(&cand) {
                    sync_unified_config_mirrors(&txt);
                    break;
                }
            }
        }
    } else if let Ok(txt) = std::fs::read_to_string(&canonical_cfg) {
        if !root_cfg.exists() {
            let _ = std::fs::write(&root_cfg, &txt);
        }
    }

    let legacy_telem = root.join("telemetry_aggregates_cache.json");
    let new_telem = unified_data_dir().join("telemetry_cache.cbin");
    if legacy_telem.is_file() && !new_telem.exists() {
        if let Ok(txt) = std::fs::read_to_string(&legacy_telem) {
            if write_compressed_app_data(&new_telem, &txt).is_ok() {
                let _ = std::fs::remove_file(&legacy_telem);
            }
        }
    }

    let legacy_ident = root.join("local_identities.json");
    let new_ident = unified_data_dir().join("local_identities.cbin");
    if legacy_ident.is_file() && !new_ident.exists() {
        if let Ok(txt) = std::fs::read_to_string(&legacy_ident) {
            if write_compressed_app_data(&new_ident, &txt).is_ok() {
                let _ = std::fs::remove_file(&legacy_ident);
            }
        }
    }

    let legacy_stats = root.join("local_match_stats.json");
    let new_stats = unified_data_dir().join("local_match_stats.json");
    if legacy_stats.is_file() && !new_stats.exists() {
        if let Ok(txt) = std::fs::read_to_string(&legacy_stats) {
            if write_compressed_app_data(&new_stats, &txt).is_ok() {
                let _ = std::fs::remove_file(&legacy_stats);
            }
        }
    }
}

pub fn enforce_unified_cache_budget() -> u64 {
    let budget_bytes: u64 = 192 * 1024 * 1024;
    let root = resolve_unified_app_data_root();
    let cache_root = unified_cache_dir();
    let tmp_root = root.join("tmp");
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut freed = 0u64;

    let now = std::time::SystemTime::now();
    let mut dirs_to_scan = vec![cache_root, tmp_root, root.join("library").join("clip_meta")];
    while let Some(dir) = dirs_to_scan.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(md) = entry.metadata() else {
                continue;
            };
            if md.is_dir() {
                dirs_to_scan.push(p);
                continue;
            }
            let name_low = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let mtime = md.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if name_low.ends_with(".tmp") {
                let age_secs = now.duration_since(mtime).map(|d| d.as_secs()).unwrap_or(0);
                if age_secs > 1800 {
                    let len = md.len();
                    if std::fs::remove_file(&p).is_ok() {
                        freed = freed.saturating_add(len);
                    }
                    continue;
                }
            }
            if name_low.ends_with(".json") && p.parent().and_then(|pr| pr.file_name()).and_then(|n| n.to_str()) == Some("clip_meta") {
                if let Ok(raw) = std::fs::read(&p) {
                    if !raw.starts_with(CLPK_MAGIC) {
                        if let Ok(s) = String::from_utf8(raw) {
                            let before_len = s.len() as u64;
                            if write_compressed_app_data(&p, &s).is_ok() {
                                let after_len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(before_len);
                                freed = freed.saturating_add(before_len.saturating_sub(after_len));
                            }
                        }
                    }
                }
            }
            files.push((p, md.len(), mtime));
        }
    }

    let total: u64 = files.iter().map(|(_, sz, _)| *sz).sum();
    if total > budget_bytes {
        files.sort_by_key(|(_, _, mt)| *mt);
        let mut excess = total - budget_bytes;
        for (p, sz, _) in files {
            if excess == 0 {
                break;
            }
            if std::fs::remove_file(&p).is_ok() {
                freed = freed.saturating_add(sz);
                excess = excess.saturating_sub(sz);
            }
        }
    }
    freed
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreUpdateInfo {
    pub available: bool,
    pub latest_version: Option<String>,
    pub store_uri: String,
}

pub fn apply_windows_startup_registration(enabled: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use std::os::windows::ffi::OsStrExt;

        const HKEY_CURRENT_USER: isize = -2147483647isize;
        const KEY_SET_VALUE: u32 = 0x0002;
        const REG_SZ: u32 = 1;

        extern "system" {
            fn RegCreateKeyExW(
                h_key: isize,
                lp_sub_key: *const u16,
                reserved: u32,
                lp_class: *const u16,
                dw_options: u32,
                sam_desired: u32,
                lp_security_attributes: *const c_void,
                phk_result: *mut isize,
                lpdw_disposition: *mut u32,
            ) -> i32;
            fn RegSetValueExW(
                h_key: isize,
                lp_value_name: *const u16,
                reserved: u32,
                dw_type: u32,
                lp_data: *const u8,
                cb_data: u32,
            ) -> i32;
            fn RegDeleteValueW(h_key: isize, lp_value_name: *const u16) -> i32;
            fn RegCloseKey(h_key: isize) -> i32;
        }

        let sub_key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let val_name: Vec<u16> = "Clotch"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut hkey: isize = 0;
        let open_res = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                sub_key.as_ptr(),
                0,
                std::ptr::null(),
                0,
                KEY_SET_VALUE,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            )
        };
        if open_res != 0 || hkey == 0 {
            return Err(format!("failed to open Windows startup registry key: {open_res}"));
        }

        let op_res = if enabled {
            let exe = std::env::current_exe()
                .map_err(|e| format!("failed to resolve executable path: {e}"))?;
            let cmd = format!("\"{}\"", exe.to_string_lossy());
            let wide_val: Vec<u16> = std::ffi::OsStr::new(&cmd)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let byte_len = (wide_val.len() * std::mem::size_of::<u16>()) as u32;
            let set_rc = unsafe {
                RegSetValueExW(
                    hkey,
                    val_name.as_ptr(),
                    0,
                    REG_SZ,
                    wide_val.as_ptr() as *const u8,
                    byte_len,
                )
            };
            if set_rc == 0 {
                Ok(())
            } else {
                Err(format!("failed to write startup registry value: {set_rc}"))
            }
        } else {
            let del_rc = unsafe { RegDeleteValueW(hkey, val_name.as_ptr()) };
            if del_rc == 0 || del_rc == 2 {
                Ok(())
            } else {
                Err(format!("failed to remove startup registry value: {del_rc}"))
            }
        };

        unsafe {
            let _ = RegCloseKey(hkey);
        }
        op_res
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Ok(())
    }
}

pub fn resolve_microsoft_store_uri() -> String {
    let default_id = "9NQ5ZB85WGSL";
    if let Ok(pid) = std::env::var("CLOTCH_MS_STORE_PRODUCT_ID") {
        let clean = pid.trim();
        if !clean.is_empty() {
            return format!("ms-windows-store://pdp/?productid={clean}");
        }
    }
    let cfg_path = root_compat_config_file();
    if let Ok(raw) = std::fs::read_to_string(&cfg_path) {
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim().eq_ignore_ascii_case("ms_store_product_id") {
                    let clean = v.trim().trim_matches('"').trim();
                    if !clean.is_empty() {
                        return format!("ms-windows-store://pdp/?productid={clean}");
                    }
                }
            }
        }
    }
    format!("ms-windows-store://pdp/?productid={default_id}")
}

pub fn open_microsoft_store_update(store_uri: &str) {
    let target = if store_uri.trim().is_empty() {
        resolve_microsoft_store_uri()
    } else {
        store_uri.trim().to_string()
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", &target])
            .creation_flags(0x08000000)
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = target;
    }
}

pub fn parse_store_version_number(raw: &str) -> Option<(u32, u32, u32, u32)> {
    let trimmed = raw.trim();
    if let Ok(num) = trimmed.parse::<u64>() {
        let maj = ((num >> 48) & 0xFFFF) as u32;
        let min = ((num >> 32) & 0xFFFF) as u32;
        let bld = ((num >> 16) & 0xFFFF) as u32;
        let rev = (num & 0xFFFF) as u32;
        return Some((maj, min, bld, rev));
    }
    let clean = trimmed.trim_start_matches('v').trim_start_matches('V');
    let core = clean.split(['-', '+']).next().unwrap_or(clean);
    let mut parts = core.split('.');
    let maj = parts.next()?.parse::<u32>().ok()?;
    let min = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    let bld = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    let rev = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    Some((maj, min, bld, rev))
}

#[cfg(windows)]
fn current_app_package_version() -> (u32, u32, u32, u32) {
    #[repr(C)]
    struct PackageVersion {
        revision: u16,
        build: u16,
        minor: u16,
        major: u16,
    }
    #[repr(C)]
    struct PackageId {
        reserved: u32,
        processor_architecture: u32,
        version: PackageVersion,
        name: *const u16,
        publisher: *const u16,
        resource_id: *const u16,
        publisher_id: *const u16,
    }
    extern "system" {
        fn GetCurrentPackageId(buffer_length: *mut u32, buffer: *mut u8) -> i32;
    }
    let mut len = 0u32;
    unsafe {
        let _ = GetCurrentPackageId(&mut len, std::ptr::null_mut());
        if len > 0 {
            let mut buf = vec![0u8; len as usize];
            if GetCurrentPackageId(&mut len, buf.as_mut_ptr()) == 0 {
                let pkg_id = &*(buf.as_ptr() as *const PackageId);
                return (
                    pkg_id.version.major as u32,
                    pkg_id.version.minor as u32,
                    pkg_id.version.build as u32,
                    pkg_id.version.revision as u32,
                );
            }
        }
    }
    parse_store_version_number(env!("CARGO_PKG_VERSION")).unwrap_or((1, 0, 1, 0))
}

#[cfg(not(windows))]
fn current_app_package_version() -> (u32, u32, u32, u32) {
    parse_store_version_number(env!("CARGO_PKG_VERSION")).unwrap_or((1, 0, 1, 0))
}

pub fn check_microsoft_store_update() -> Option<StoreUpdateInfo> {
    let store_product_id = "9NQ5ZB85WGSL";
    let default_uri = format!("ms-windows-store://pdp/?productid={store_product_id}");
    let current_ver = current_app_package_version();

    let api_url = format!(
        "https://displaycatalog.mp.microsoft.com/v7/products/{store_product_id}?market=US&languages=en-US"
    );

    if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        let store_info = rt.block_on(async {
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(6))
                .build()
                .ok()?;
            let resp = client.get(&api_url).send().await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let data: serde_json::Value = resp.json().await.ok()?;
            let skus = data.pointer("/Product/DisplaySkuAvailabilities")?.as_array()?;
            for sku in skus {
                if let Some(pkgs) = sku.pointer("/Sku/Properties/Packages").and_then(|v| v.as_array()) {
                    for pkg in pkgs {
                        if let Some(v_str) = pkg.get("Version").and_then(|v| v.as_str()) {
                            if let Some(parsed) = parse_store_version_number(v_str) {
                                return Some(parsed);
                            }
                        }
                    }
                }
            }
            None
        });

        if let Some((s_maj, s_min, s_bld, s_rev)) = store_info {
            let latest_str = format!("{s_maj}.{s_min}.{s_bld}.{s_rev}");
            let is_newer = (s_maj, s_min, s_bld, s_rev) > current_ver;
            return Some(StoreUpdateInfo {
                available: is_newer,
                latest_version: Some(latest_str),
                store_uri: default_uri,
            });
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_legacy_config_migration_enables_separate_tracks() {
        let legacy_content = "fps = 60\nseparate_audio_tracks = false\nlow_end_mode = false\n";
        let (migrated, eff, ver) = migrate_legacy_config_str(legacy_content);
        assert_eq!(ver, CURRENT_CONFIG_SCHEMA_VERSION);
        assert!(eff);
        assert!(migrated.contains("schema_version = 2"));
        assert!(migrated.contains("separate_audio_tracks = true"));
        assert!(!migrated.contains("low_end_mode"));
    }

    #[test]
    fn test_legacy_config_migration_ignores_low_end_keys() {
        let legacy_content = "fps = 60\nseparate_audio_tracks = false\nlow_end_mode = true\n";
        let (migrated, eff, ver) = migrate_legacy_config_str(legacy_content);
        assert_eq!(ver, CURRENT_CONFIG_SCHEMA_VERSION);
        assert!(eff);
        assert!(migrated.contains("schema_version = 2"));
        assert!(migrated.contains("separate_audio_tracks = true"));
        assert!(!migrated.contains("low_end_mode"));
    }

    #[test]
    fn test_schema_2_config_respects_user_choice() {
        let schema2_content = "schema_version = 2\nseparate_audio_tracks = false\n";
        let (migrated, eff, ver) = migrate_legacy_config_str(schema2_content);
        assert_eq!(ver, 2);
        assert!(!eff);
        assert!(migrated.contains("schema_version = 2"));
        assert!(migrated.contains("separate_audio_tracks = false"));
    }

    #[test]
    fn test_stem_unavailable_reasons() {
        assert_eq!(stem_unavailable_reason(StemCapabilityStatus::Available), None);
        assert!(stem_unavailable_reason(StemCapabilityStatus::DisabledByConfig).is_some());

        let os_str = stem_unavailable_reason(StemCapabilityStatus::UnavailableOsBuild { build: 18362 });
        assert!(os_str.unwrap().contains("18362"));

        let act_str = stem_unavailable_reason(StemCapabilityStatus::ActivationFailed {
            detail: "HRESULT 0x88890001 on build 19045".to_string(),
        });
        assert!(act_str.unwrap().contains("0x88890001"));
    }

    #[test]
    fn test_banner_formatting() {
        let banner_ok = format_audio_tracks_banner(true, None);
        assert!(banner_ok.contains("Multi-Track Dynamic Stem Separation"));

        let banner_fail = format_audio_tracks_banner(false, Some("stems disabled in configuration"));
        assert_eq!(
            banner_fail,
            "Single Master Track (stems disabled in configuration)"
        );
    }
}