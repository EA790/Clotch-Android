use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const MOD_ALT_FLAG: u32 = 0x0001;
pub const MOD_CONTROL_FLAG: u32 = 0x0002;
pub const MOD_SHIFT_FLAG: u32 = 0x0004;
pub const MOD_WIN_FLAG: u32 = 0x0008;
#[allow(dead_code)]
pub const MOD_NOREPEAT_FLAG: u32 = 0x4000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Fps {
    Fps30,
    #[default]
    Fps60,
    Fps120,
    Custom(u32),
}

impl Fps {
    pub fn from_u32(val: u32) -> Self {
        match val {
            30 => Self::Fps30,
            60 => Self::Fps60,
            120 => Self::Fps120,
            other => Self::Custom(other.clamp(15, 240)),
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        let lower = raw.trim().to_lowercase();
        let head = lower.split(['(', ' ']).next().unwrap_or(&lower).trim();
        let no_prefix = head.strip_prefix("fps_").unwrap_or(head);
        let clean = no_prefix
            .strip_suffix("_fps")
            .or_else(|| no_prefix.strip_suffix("fps"))
            .unwrap_or(no_prefix)
            .trim();
        let digits: String = clean.chars().take_while(|c| c.is_ascii_digit()).collect();
        let val = digits.parse::<u32>().ok()?;
        if (15..=240).contains(&val) {
            Some(Self::from_u32(val))
        } else {
            None
        }
    }

    pub fn as_u32(self) -> u32 {
        match self {
            Self::Fps30 => 30,
            Self::Fps60 => 60,
            Self::Fps120 => 120,
            Self::Custom(v) => v.clamp(15, 240),
        }
    }

    pub fn frame_interval(self) -> Duration {
        Duration::from_nanos(1_000_000_000 / self.as_u32().max(1) as u64)
    }
}

pub fn parse_duration_secs(raw: &str) -> Option<u64> {
    let s = raw.trim().to_lowercase();
    if s.is_empty() || s.contains('-') || s.starts_with('+') {
        return None;
    }
    if let Ok(plain) = s.parse::<u64>() {
        return Some(plain.clamp(1, 1_000_000));
    }
    if let Ok(plain_f) = s.parse::<f64>() {
        if plain_f.is_finite() && plain_f > 0.0 && plain_f <= u64::MAX as f64 {
            return Some((plain_f.round() as u64).clamp(1, 1_000_000));
        }
        return None;
    }
    if s.contains(':') {
        let parts: Vec<&str> = s.split(':').collect();
        if parts.len() == 2 {
            let mins = parts[0].trim().parse::<u64>().ok()?;
            let secs = parts[1].trim().parse::<u64>().ok()?;
            let total = mins.checked_mul(60)?.checked_add(secs)?;
            return Some(total.clamp(1, 1_000_000));
        } else if parts.len() == 3 {
            let hrs = parts[0].trim().parse::<u64>().ok()?;
            let mins = parts[1].trim().parse::<u64>().ok()?;
            let secs = parts[2].trim().parse::<u64>().ok()?;
            let total = hrs
                .checked_mul(3600)?
                .checked_add(mins.checked_mul(60)?)?
                .checked_add(secs)?;
            return Some(total.clamp(1, 1_000_000));
        }
        return None;
    }

    let mut total_secs: u64 = 0;
    let mut num_buf = String::new();
    let mut unit_buf = String::new();
    let mut matched_any = false;
    let mut saw_space_after_num = false;

    let apply_part = |num_s: &str, unit_s: &str, acc: &mut u64| -> Option<()> {
        let mult: u64 = match unit_s {
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "" | "s" | "sec" | "secs" | "second" | "seconds" => 1,
            _ => return None,
        };
        let part_secs = if num_s.contains('.') {
            let val = num_s.parse::<f64>().ok()?;
            if !val.is_finite() || val < 0.0 {
                return None;
            }
            let prod = val * (mult as f64);
            if !prod.is_finite() || prod > u64::MAX as f64 {
                return None;
            }
            prod.round() as u64
        } else {
            let val = num_s.parse::<u64>().ok()?;
            val.checked_mul(mult)?
        };
        *acc = acc.checked_add(part_secs)?;
        Some(())
    };

    for ch in s.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            if !unit_buf.is_empty() {
                if num_buf.is_empty() {
                    return None;
                }
                apply_part(&num_buf, &unit_buf, &mut total_secs)?;
                matched_any = true;
                num_buf.clear();
                unit_buf.clear();
                saw_space_after_num = false;
            } else if saw_space_after_num {
                return None;
            }
            num_buf.push(ch);
        } else if ch.is_ascii_alphabetic() {
            if num_buf.is_empty() {
                return None;
            }
            saw_space_after_num = false;
            unit_buf.push(ch);
        } else if ch.is_whitespace() {
            if !num_buf.is_empty() && unit_buf.is_empty() {
                saw_space_after_num = true;
            }
        } else {
            return None;
        }
    }

    if !num_buf.is_empty() {
        apply_part(&num_buf, &unit_buf, &mut total_secs)?;
        matched_any = true;
    } else if !unit_buf.is_empty() {
        return None;
    }

    if matched_any && total_secs > 0 {
        Some(total_secs.min(1_000_000))
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Keybind {
    pub label: String,
    pub vk: u32,
    pub modifiers: u32,
    #[serde(default)]
    pub extra_vks: Vec<u32>,
}

impl Keybind {
    pub fn new(label: impl Into<String>, vk: u32, modifiers: u32) -> Self {
        Self {
            label: label.into(),
            vk,
            modifiers,
            extra_vks: Vec::new(),
        }
    }

    pub fn is_register_hotkey_compatible(&self) -> bool {
        self.vk != 0 && self.extra_vks.is_empty()
    }

    pub fn matches_keys(&self, other: &Self) -> bool {
        if self.modifiers != other.modifiers || self.vk != other.vk || self.extra_vks.len() != other.extra_vks.len() {
            return false;
        }
        let mut a = self.extra_vks.clone();
        let mut b = other.extra_vks.clone();
        a.sort_unstable();
        b.sort_unstable();
        a == b
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut modifiers = 0u32;
        let mut main_vk: Option<u32> = None;
        let mut extra_vks: Vec<u32> = Vec::new();
        let mut mod_labels: Vec<String> = Vec::new();
        let mut key_labels: Vec<String> = Vec::new();

        for token in trimmed.split('+').map(str::trim).filter(|t| !t.is_empty()) {
            let upper = token.to_uppercase();
            match upper.as_str() {
                "CTRL" | "CONTROL" | "LCTRL" | "RCTRL" => {
                    if (modifiers & MOD_CONTROL_FLAG) == 0 {
                        modifiers |= MOD_CONTROL_FLAG;
                        mod_labels.push("Ctrl".to_string());
                    }
                }
                "ALT" | "LALT" | "RALT" | "MENU" => {
                    if (modifiers & MOD_ALT_FLAG) == 0 {
                        modifiers |= MOD_ALT_FLAG;
                        mod_labels.push("Alt".to_string());
                    }
                }
                "SHIFT" | "LSHIFT" | "RSHIFT" => {
                    if (modifiers & MOD_SHIFT_FLAG) == 0 {
                        modifiers |= MOD_SHIFT_FLAG;
                        mod_labels.push("Shift".to_string());
                    }
                }
                "WIN" | "SUPER" | "META" | "LWIN" | "RWIN" => {
                    if (modifiers & MOD_WIN_FLAG) == 0 {
                        modifiers |= MOD_WIN_FLAG;
                        mod_labels.push("Win".to_string());
                    }
                }
                key_tok => {
                    let (vk, canonical) = parse_virtual_key_token(key_tok)?;
                    if main_vk.is_none() {
                        main_vk = Some(vk);
                        key_labels.push(canonical);
                    } else if main_vk != Some(vk) && !extra_vks.contains(&vk) {
                        extra_vks.push(vk);
                        key_labels.push(canonical);
                    }
                }
            }
        }

        if main_vk.is_none() && modifiers == 0 {
            return None;
        }
        let vk = main_vk.unwrap_or(0);
        let mut label_parts = mod_labels;
        label_parts.extend(key_labels);
        Some(Self {
            label: label_parts.join("+"),
            vk,
            modifiers,
            extra_vks,
        })
    }
}

fn parse_virtual_key_token(token: &str) -> Option<(u32, String)> {
    let up = token.trim().to_uppercase();
    if let Some(f_num_str) = up.strip_prefix('F') {
        if let Ok(f_num) = f_num_str.parse::<u32>() {
            if (1..=24).contains(&f_num) {
                return Some((0x70 + (f_num - 1), format!("F{f_num}")));
            }
        }
    }
    if up.len() == 1 {
        let ch = up.chars().next()?;
        if ch.is_ascii_uppercase() {
            return Some((ch as u32, ch.to_string()));
        }
        if ch.is_ascii_digit() {
            return Some((ch as u32, ch.to_string()));
        }
    }
    if let Some(numpad_str) = up.strip_prefix("NUMPAD").or_else(|| up.strip_prefix("NUM")) {
        let numpad_trimmed = numpad_str.trim_start_matches('_');
        if let Ok(n) = numpad_trimmed.parse::<u32>() {
            if n <= 9 {
                return Some((0x60 + n, format!("Numpad{n}")));
            }
        }
    }
    match up.as_str() {
        "INSERT" | "INS" => Some((0x2D, "Insert".to_string())),
        "DELETE" | "DEL" => Some((0x2E, "Delete".to_string())),
        "HOME" => Some((0x24, "Home".to_string())),
        "END" => Some((0x23, "End".to_string())),
        "PAGEUP" | "PGUP" | "PRIOR" => Some((0x21, "PageUp".to_string())),
        "PAGEDOWN" | "PGDN" | "NEXT" => Some((0x22, "PageDown".to_string())),
        "PRINTSCREEN" | "PRTSC" | "SNAPSHOT" => Some((0x2C, "PrintScreen".to_string())),
        "SCROLLLOCK" | "SCROLL" => Some((0x91, "ScrollLock".to_string())),
        "PAUSE" | "BREAK" => Some((0x13, "Pause".to_string())),
        "SPACE" | "SPACEBAR" => Some((0x20, "Space".to_string())),
        "TAB" => Some((0x09, "Tab".to_string())),
        "ENTER" | "RETURN" => Some((0x0D, "Enter".to_string())),
        "BACKSPACE" | "BACK" => Some((0x08, "Backspace".to_string())),
        "ESCAPE" | "ESC" => Some((0x1B, "Esc".to_string())),
        "UP" | "UPARROW" => Some((0x26, "Up".to_string())),
        "DOWN" | "DOWNARROW" => Some((0x28, "Down".to_string())),
        "LEFT" | "LEFTARROW" => Some((0x25, "Left".to_string())),
        "RIGHT" | "RIGHTARROW" => Some((0x27, "Right".to_string())),
        "MULTIPLY" | "NUMPAD_MULTIPLY" => Some((0x6A, "NumpadMultiply".to_string())),
        "ADD" | "NUMPAD_ADD" => Some((0x6B, "NumpadAdd".to_string())),
        "SUBTRACT" | "NUMPAD_SUBTRACT" => Some((0x6D, "NumpadSubtract".to_string())),
        "DECIMAL" | "NUMPAD_DECIMAL" => Some((0x6E, "NumpadDecimal".to_string())),
        "DIVIDE" | "NUMPAD_DIVIDE" => Some((0x6F, "NumpadDivide".to_string())),
        "TILDE" | "GRAVE" | "`" | "~" => Some((0xC0, "`".to_string())),
        "MINUS" | "-" => Some((0xBD, "-".to_string())),
        "EQUALS" | "PLUS" | "=" => Some((0xBB, "=".to_string())),
        "LBRACKET" | "[" => Some((0xDB, "[".to_string())),
        "RBRACKET" | "]" => Some((0xDD, "]".to_string())),
        "BACKSLASH" | "\\" => Some((0xDC, "\\".to_string())),
        "SEMICOLON" | ";" => Some((0xBA, ";".to_string())),
        "QUOTE" | "APOSTROPHE" | "'" => Some((0xDE, "'".to_string())),
        "COMMA" | "," => Some((0xBC, ",".to_string())),
        "PERIOD" | "." => Some((0xBE, ".".to_string())),
        "SLASH" | "/" => Some((0xBF, "/".to_string())),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeybindsConfig {
    pub replay_clip: Keybind,
    pub direct_clip: Keybind,
    pub discord_clip: Keybind,
    pub mic_mute: Keybind,
}

impl Default for KeybindsConfig {
    fn default() -> Self {
        Self {
            replay_clip: Keybind::new("F8", 0x77, 0),
            direct_clip: Keybind::new("F9", 0x78, 0),
            discord_clip: Keybind::new("F10", 0x79, 0),
            mic_mute: Keybind::new("F7", 0x76, 0),
        }
    }
}

impl KeybindsConfig {
    pub fn apply_key_value(&mut self, key: &str, val: &str) {
        match key {
            "hotkey_replay" | "replay_keybind" | "keybind_replay" | "key_replay" => {
                if let Some(kb) = Keybind::parse(val) {
                    self.replay_clip = kb;
                }
            }
            "hotkey_direct"
            | "hotkey_direct_clip"
            | "direct_clip_keybind"
            | "keybind_direct"
            | "key_direct" => {
                if let Some(kb) = Keybind::parse(val) {
                    self.direct_clip = kb;
                }
            }
            "hotkey_discord"
            | "discord_keybind"
            | "keybind_discord"
            | "key_discord" => {
                if let Some(kb) = Keybind::parse(val) {
                    self.discord_clip = kb;
                }
            }
            "hotkey_mic_mute"
            | "hotkey_mute"
            | "mic_mute_keybind"
            | "keybind_mic_mute"
            | "key_mic_mute" => {
                if let Some(kb) = Keybind::parse(val) {
                    self.mic_mute = kb;
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Quality {
    Low,
    Medium,
    #[default]
    High,
    Lossless,
}

impl Quality {
    pub fn parse_str(raw: &str) -> Option<Self> {
        let lower = raw.trim().to_lowercase();
        let token = lower.split(['(', ' ', '-']).next().unwrap_or(&lower).trim();
        match token {
            "low" => Some(Self::Low),
            "medium" | "med" | "standard" | "balanced" => Some(Self::Medium),
            "high" => Some(Self::High),
            "lossless" | "ultra" | "max" => Some(Self::Lossless),
            _ => None,
        }
    }

    pub fn bitrate_kbps(self, fps: u32) -> u32 {
        let mult = if fps >= 120 {
            1.85
        } else if fps >= 90 {
            1.55
        } else if fps >= 60 {
            1.25
        } else {
            1.0
        };
        let base = match self {
            Self::Low => 5500,
            Self::Medium => 10000,
            Self::High => 16000,
            Self::Lossless => 28000,
        };
        (base as f64 * mult) as u32
    }

    pub fn bitrate_kbps_for(self, fps: u32, width: u32, height: u32) -> u32 {
        let base = self.bitrate_kbps(fps) as f64;
        let pixels = (width as f64) * (height as f64);
        let ref_pixels = 1920.0 * 1080.0;
        let ratio = (pixels / ref_pixels).clamp(0.5, 4.0);
        let scaled = base * ratio;
        if scaled <= 0.0 {
            0
        } else if scaled >= u32::MAX as f64 {
            u32::MAX
        } else {
            scaled.round() as u32
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Container {
    #[default]
    Mp4,
    Mkv,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CapturePolicy {
    GameOnly,
    #[default]
    DesktopAlways,
}

impl CapturePolicy {
    pub fn parse_str(raw: &str) -> Option<Self> {
        let lower = raw.trim().to_lowercase();
        let head = lower.split('(').next().unwrap_or(&lower).trim();
        match head {
            "game_only" | "gameonly" | "game" | "game only" | "game_only_explicit" => {
                Some(Self::GameOnly)
            }
            "desktop_always" | "desktopalways" | "desktop" | "always" | "desktop always" => {
                Some(Self::DesktopAlways)
            }
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::GameOnly => "game_only",
            Self::DesktopAlways => "desktop_always",
        }
    }
}

impl Container {
    pub fn parse_str(raw: &str) -> Option<Self> {
        let lower = raw.trim().to_lowercase();
        let token = lower
            .split(['(', ' ', '.'])
            .find(|s| !s.is_empty())
            .unwrap_or(&lower);
        match token {
            "mp4" | "mpeg4" => Some(Self::Mp4),
            "mkv" | "matroska" => Some(Self::Mkv),
            _ => None,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "mkv",
        }
    }

    pub fn format_name(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "matroska",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AudioMode {
    None,
    SystemOnly,
    MicOnly,
    #[default]
    Both,
}

impl AudioMode {
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_lowercase().as_str() {
            "none" | "off" | "disabled" | "false" => Some(Self::None),
            "system" | "system_only" | "desktop" => Some(Self::SystemOnly),
            "mic" | "mic_only" | "microphone" => Some(Self::MicOnly),
            "both" | "all" | "system+mic" => Some(Self::Both),
            _ => None,
        }
    }

    pub fn to_usize(self) -> usize {
        match self {
            Self::None => 0,
            Self::SystemOnly => 1,
            Self::MicOnly => 2,
            Self::Both => 3,
        }
    }

    pub fn from_usize(v: usize) -> Self {
        match v {
            0 => Self::None,
            1 => Self::SystemOnly,
            2 => Self::MicOnly,
            _ => Self::Both,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum StorageMode {
    #[default]
    AutoPartition,
    Custom(PathBuf),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StorageConfig {
    pub mode: StorageMode,
    pub min_free_gb: u64,
    /// Where finished clips are published on Android.
    ///
    /// A phone has no path the app may write directly outside its sandbox, so
    /// recordings are made privately and then copied into a shared collection.
    /// The value is the subfolder under the user's video collection, e.g.
    /// `Clotch` for `Movies/Clotch`. Empty means "do not publish": the clip
    /// stays in the app's own storage only. Desktop ignores this field, because
    /// there `mode` already points at a real directory.
    #[serde(default = "default_publish_folder")]
    pub publish_folder: String,
}

pub fn default_publish_folder() -> String {
    "Clotch".to_string()
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            mode: StorageMode::AutoPartition,
            min_free_gb: 10,
            publish_folder: default_publish_folder(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventKindTimingRule {
    pub kind: String,
    pub pre_roll_ms: u64,
    pub post_roll_ms: u64,
    pub merge_gap_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecorderConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub fps: Fps,
    pub quality: Quality,
    pub container: Container,
    pub pre_roll_secs: u64,
    pub post_roll_secs: u64,
    #[serde(default = "default_max_clip_duration_secs")]
    pub max_clip_duration_secs: u64,
    #[serde(default = "default_manual_lookback_secs")]
    pub manual_lookback_secs: u64,
    #[serde(default = "default_event_timing_rules")]
    pub event_timing_rules: Vec<EventKindTimingRule>,
    pub audio: AudioMode,
    #[serde(default = "default_audio_bitrate_kbps")]
    pub audio_bitrate_kbps: u32,
    #[serde(default)]
    pub mic_device: Option<String>,
    #[serde(default)]
    pub mic_muted: bool,
    #[serde(default = "default_separate_audio_tracks")]
    pub separate_audio_tracks: bool,
    pub storage: StorageConfig,
    pub buffer_duration_secs: u64,
    pub direct_clip_duration_secs: u64,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub keybinds: KeybindsConfig,
    #[serde(default = "default_share_anonymous_stats")]
    pub share_anonymous_stats: bool,
    #[serde(default = "default_appearance")]
    pub appearance: String,
    #[serde(default = "default_launch_on_startup")]
    pub launch_on_startup: bool,
    #[serde(default)]
    pub capture_policy: CapturePolicy,
    #[serde(default = "default_music_apps")]
    pub music_apps: Vec<String>,
    #[serde(default)]
    pub diagnostics_enabled: bool,
    #[serde(default = "default_auto_clip_visual_detection")]
    pub auto_clip_visual_detection: bool,
    #[serde(default = "default_async_nonblocking_clip_save")]
    pub async_nonblocking_clip_save: bool,
    #[serde(default = "default_filter_enabled")]
    pub filter_hud_suppression: bool,
    #[serde(default = "default_filter_enabled")]
    pub filter_stats_connected_hud_suppression: bool,
    #[serde(default = "default_filter_enabled")]
    pub filter_presence_in_match_gate: bool,
    #[serde(default = "default_filter_enabled")]
    pub filter_cooldown: bool,
    #[serde(default = "default_filter_enabled")]
    pub filter_dedup: bool,
    #[serde(default = "default_filter_enabled")]
    pub filter_window_lock: bool,
    #[serde(default = "default_filter_enabled")]
    pub filter_combat_noise: bool,
    #[serde(default)]
    pub privacy_consent_decided: bool,
    #[serde(default = "default_include_estimated_stats")]
    pub include_estimated_stats: bool,
    #[serde(default)]
    pub scale_mode: super::geometry::ScaleMode,
    #[serde(default = "default_gop_secs")]
    pub gop_secs: u32,
    #[serde(default = "default_source_latency_hud_ms")]
    pub source_latency_hud_ms: u64,
    #[serde(default = "default_source_latency_sports_hud_ms")]
    pub source_latency_sports_hud_ms: u64,
    #[serde(default = "default_source_latency_log_ms")]
    pub source_latency_log_ms: u64,
    #[serde(default = "default_source_latency_poll_ms")]
    pub source_latency_poll_ms: u64,
    #[serde(default)]
    pub source_latency_rules: BTreeMap<String, u64>,
}

fn default_gop_secs() -> u32 {
    2
}

fn default_source_latency_hud_ms() -> u64 {
    700
}

fn default_source_latency_sports_hud_ms() -> u64 {
    3500
}

fn default_source_latency_log_ms() -> u64 {
    350
}

fn default_source_latency_poll_ms() -> u64 {
    250
}

fn default_include_estimated_stats() -> bool {
    true
}

fn default_auto_clip_visual_detection() -> bool {
    true
}

fn default_async_nonblocking_clip_save() -> bool {
    true
}

fn default_filter_enabled() -> bool {
    true
}

pub(crate) fn sync_runtime_filter_switches(cfg: &RecorderConfig) {
    crate::tracker::set_experimental_hud_pixel_enabled(cfg.auto_clip_visual_detection);
    crate::tracker::set_hud_suppression_filter_enabled(cfg.filter_hud_suppression);
    crate::tracker::set_stats_connected_hud_suppression_filter_enabled(
        cfg.filter_stats_connected_hud_suppression,
    );
    crate::tracker::set_presence_in_match_gate_filter_enabled(cfg.filter_presence_in_match_gate);
    crate::tracker::set_cooldown_filter_enabled(cfg.filter_cooldown);
    crate::tracker::set_dedup_filter_enabled(cfg.filter_dedup);
    crate::tracker::set_window_lock_filter_enabled(cfg.filter_window_lock);
    crate::tracker::set_combat_noise_filter_enabled(cfg.filter_combat_noise);
}

fn default_max_clip_duration_secs() -> u64 {
    120
}

fn default_manual_lookback_secs() -> u64 {
    30
}

pub fn default_event_timing_rules() -> Vec<EventKindTimingRule> {
    vec![
        EventKindTimingRule {
            kind: "ace".to_string(),
            pre_roll_ms: 14_000,
            post_roll_ms: 10_000,
            merge_gap_ms: 35_000,
        },
        EventKindTimingRule {
            kind: "clutch".to_string(),
            pre_roll_ms: 14_000,
            post_roll_ms: 10_000,
            merge_gap_ms: 30_000,
        },
        EventKindTimingRule {
            kind: "multikill".to_string(),
            pre_roll_ms: 12_000,
            post_roll_ms: 9_000,
            merge_gap_ms: 25_000,
        },
        EventKindTimingRule {
            kind: "goal".to_string(),
            pre_roll_ms: 12_000,
            post_roll_ms: 8_000,
            merge_gap_ms: 20_000,
        },
        EventKindTimingRule {
            kind: "kill".to_string(),
            pre_roll_ms: 10_000,
            post_roll_ms: 8_000,
            merge_gap_ms: 25_000,
        },
        EventKindTimingRule {
            kind: "manual".to_string(),
            pre_roll_ms: 30_000,
            post_roll_ms: 0,
            merge_gap_ms: 15_000,
        },
    ]
}

fn default_schema_version() -> u32 {
    crate::core::config::CURRENT_CONFIG_SCHEMA_VERSION
}

fn default_audio_bitrate_kbps() -> u32 {
    128
}

fn default_separate_audio_tracks() -> bool {
    true
}

fn default_music_apps() -> Vec<String> {
    vec![
        "spotify.exe".to_string(),
        "musicbee.exe".to_string(),
        "foobar2000.exe".to_string(),
        "itunes.exe".to_string(),
        "applemusic.exe".to_string(),
        "vlc.exe".to_string(),
        "chrome.exe".to_string(),
        "msedge.exe".to_string(),
        "firefox.exe".to_string(),
        "brave.exe".to_string(),
        "opera.exe".to_string(),
    ]
}

fn default_share_anonymous_stats() -> bool {
    true
}

fn default_appearance() -> String {
    "system".to_string()
}

fn default_launch_on_startup() -> bool {
    true
}

fn strip_line_comment(raw: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut cut_idx = raw.len();
    for (i, ch) in raw.char_indices() {
        match ch {
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' | ';' if !in_double && !in_single => {
                cut_idx = i;
                break;
            }
            _ => {}
        }
    }
    &raw[..cut_idx]
}

pub fn clean_config_value(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        return &trimmed[1..trimmed.len() - 1];
    }
    strip_line_comment(trimmed)
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
}

pub fn parse_resolution_pair(raw: &str) -> Option<(u32, u32)> {
    let lower = raw.trim().to_lowercase();
    let head = lower.split(['(', ' ']).next().unwrap_or(&lower).trim();
    match head {
        "720p" | "hd" => return Some((1280, 720)),
        "900p" => return Some((1600, 900)),
        "1080p" | "fhd" => return Some((1920, 1080)),
        "1440p" | "2k" | "qhd" => return Some((2560, 1440)),
        "2160p" | "4k" | "uhd" => return Some((3840, 2160)),
        _ => {}
    }
    let candidate = if let Some(start) = lower.find('(') {
        lower[start + 1..].trim_end_matches(')').trim()
    } else {
        lower.as_str()
    };
    let (w_s, h_s) = candidate.split_once('x').or_else(|| head.split_once('x'))?;
    let w_digits: String = w_s.chars().filter(|c| c.is_ascii_digit()).collect();
    let h_digits: String = h_s.chars().filter(|c| c.is_ascii_digit()).collect();
    let w = w_digits.parse::<u32>().ok()?;
    let h = h_digits.parse::<u32>().ok()?;
    if (64..=7680).contains(&w) && (64..=4320).contains(&h) {
        Some((w & !1, h & !1))
    } else {
        None
    }
}

fn portable_exe_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.to_path_buf();
    if dir.join("portable.flag").is_file() {
        Some(dir)
    } else {
        None
    }
}

fn primary_config_save_path() -> PathBuf {
    if let Some(dir) = portable_exe_dir() {
        return dir.join("clotch_config.toml");
    }
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("Clotch").join("clotch_config.toml");
        }
        if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local_appdata)
                .join("Clotch")
                .join("clotch_config.toml");
        }
        std::env::temp_dir()
            .join("Clotch")
            .join("clotch_config.toml")
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("clotch").join("clotch_config.toml");
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home)
                    .join(".config")
                    .join("clotch")
                    .join("clotch_config.toml");
            }
        }
        std::env::temp_dir()
            .join("clotch")
            .join("clotch_config.toml")
    }
}

fn atomic_write_with_backup(
    target_path: &Path,
    body: &str,
    create_backup: bool,
) -> Result<(), String> {
    if let Some(parent) = target_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!("failed to create config directory {}: {e}", parent.display())
            })?;
        }
    }
    if create_backup && target_path.is_file() {
        if let Some(name) = target_path.file_name() {
            let mut bak_name = name.to_os_string();
            bak_name.push(".bak");
            let bak_path = target_path.with_file_name(bak_name);
            if !bak_path.exists() {
                let _ = std::fs::copy(target_path, &bak_path);
            }
        }
    }
    let mut tmp_name = target_path
        .file_name()
        .unwrap_or_default()
        .to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = target_path.with_file_name(tmp_name);
    {
        let mut file = std::fs::File::create(&tmp_path).map_err(|e| {
            format!("failed to create temp config {}: {e}", tmp_path.display())
        })?;
        if let Err(e) = file.write_all(body.as_bytes()) {
            drop(file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("failed to write temp config {}: {e}", tmp_path.display()));
        }
        if let Err(e) = file.flush() {
            drop(file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("failed to flush temp config {}: {e}", tmp_path.display()));
        }
        if let Err(e) = file.sync_all() {
            drop(file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("failed to sync temp config {}: {e}", tmp_path.display()));
        }
    }
    if let Err(e) = std::fs::rename(&tmp_path, target_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to rename {} to {}: {e}",
            tmp_path.display(),
            target_path.display()
        ));
    }
    Ok(())
}

fn is_accepted_section(section: Option<&str>) -> bool {
    match section {
        None => true,
        Some(sec) => matches!(
            sec,
            "clotch" | "recorder" | "settings" | "general" | "keybinds" | "hotkeys"
        ),
    }
}

pub(crate) fn sort_config_candidates(
    candidates: Vec<PathBuf>,
    primary: &Path,
) -> Vec<PathBuf> {
    let mut deduped: Vec<PathBuf> = Vec::new();
    for c in candidates {
        if !deduped.contains(&c) {
            deduped.push(c);
        }
    }
    let Some(primary_dir) = primary.parent() else {
        return deduped;
    };
    let mut non_primary: Vec<PathBuf> = Vec::new();
    let mut in_primary_keybinds: Vec<PathBuf> = Vec::new();
    let mut in_primary_config: Vec<PathBuf> = Vec::new();
    let mut in_primary_other: Vec<PathBuf> = Vec::new();

    for c in deduped {
        if c.parent() == Some(primary_dir) {
            let name_low = c
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if name_low == "keybinds.toml" {
                in_primary_keybinds.push(c);
            } else if name_low == "clotch_config.toml" {
                in_primary_config.push(c);
            } else {
                in_primary_other.push(c);
            }
        } else {
            non_primary.push(c);
        }
    }
    non_primary.extend(in_primary_keybinds);
    non_primary.extend(in_primary_config);
    non_primary.extend(in_primary_other);
    non_primary
}

pub fn locate_keybinds_or_config_files() -> Vec<PathBuf> {
    if let Some(dir) = portable_exe_dir() {
        let candidates = [dir.join("keybinds.toml"), dir.join("clotch_config.toml")];
        let mut existing = Vec::new();
        for c in candidates {
            if c.is_file() && !existing.contains(&c) {
                existing.push(c);
            }
        }
        return existing;
    }

    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("keybinds.toml"));
            candidates.push(dir.join("clotch_config.toml"));
        }
    }
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        let p = PathBuf::from(local_appdata).join("Clotch");
        candidates.push(p.join("keybinds.toml"));
        candidates.push(p.join("clotch_config.toml"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            let p = PathBuf::from(xdg).join("clotch");
            candidates.push(p.join("keybinds.toml"));
            candidates.push(p.join("clotch_config.toml"));
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            let p = PathBuf::from(home).join(".config/clotch");
            candidates.push(p.join("keybinds.toml"));
            candidates.push(p.join("clotch_config.toml"));
        }
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let p = PathBuf::from(appdata).join("Clotch");
        candidates.push(p.join("keybinds.toml"));
        candidates.push(p.join("clotch_config.toml"));
    }
    let existing: Vec<PathBuf> = candidates.into_iter().filter(|c| c.is_file()).collect();
    sort_config_candidates(existing, &primary_config_save_path())
}

impl RecorderConfig {
    pub fn validate(&mut self) {
        self.pre_roll_secs = self.pre_roll_secs.max(1);
        self.post_roll_secs = self.post_roll_secs.max(1);
        let min_roll = self.pre_roll_secs.saturating_add(self.post_roll_secs);
        self.buffer_duration_secs = self.buffer_duration_secs.clamp(min_roll, 7200);
        self.max_clip_duration_secs = self.max_clip_duration_secs.clamp(min_roll, 3600);
        self.width = self.width.clamp(64, 7680) & !1;
        self.height = self.height.clamp(64, 4320) & !1;
        self.gop_secs = self.gop_secs.clamp(1, 10);
        self.source_latency_hud_ms = self.source_latency_hud_ms.clamp(0, 15_000);
        self.source_latency_sports_hud_ms = self.source_latency_sports_hud_ms.clamp(0, 20_000);
        self.source_latency_log_ms = self.source_latency_log_ms.clamp(0, 10_000);
        self.source_latency_poll_ms = self.source_latency_poll_ms.clamp(0, 10_000);
        for v in self.source_latency_rules.values_mut() {
            *v = (*v).clamp(0, 30_000);
        }
    }

    pub fn load() -> Self {
        let mut cfg = Self::default();
        cfg.load_overrides_from_config_files();
        cfg.validate();
        let video_bps = (cfg
            .quality
            .bitrate_kbps_for(cfg.fps.as_u32(), cfg.width, cfg.height)
            as u64)
            .saturating_mul(1000)
            / 8;
        let audio_bps = (cfg.audio_bitrate_kbps as u64).saturating_mul(1000) / 8;
        let hot_cap = super::buffer::hot_video_resident_budget_bytes() as u64;
        let spill_cap = super::buffer::spill_budget_bytes() as u64;
        let audio_tracks = if cfg.separate_audio_tracks { 10u64 } else { 1u64 };
        let hot_audio_cap: u64 = 64 * 1024 * 1024;
        let total_video_bytes = video_bps.saturating_mul(cfg.buffer_duration_secs);
        let hot_video_bytes = total_video_bytes.min(hot_cap);
        let hot_audio_bytes = audio_bps
            .saturating_mul(audio_tracks)
            .saturating_mul(cfg.buffer_duration_secs)
            .min(hot_audio_cap);
        let hot_ram_bytes = hot_video_bytes.saturating_add(hot_audio_bytes);
        let ram_warn_limit: u64 = 256 * 1024 * 1024;
        let disk_limit = hot_cap.saturating_add(spill_cap);
        if hot_ram_bytes > ram_warn_limit || total_video_bytes > disk_limit {
            super::diag::log_line(
                "CONFIG_WARN",
                &format!(
                    "estimated_buffer_bytes={} exceeds_limit_bytes={} hot_ram_bytes={} spill_limit_bytes={} buffer_duration_secs={} fps={} width={} height={} audio_bitrate_kbps={}",
                    total_video_bytes,
                    disk_limit,
                    hot_ram_bytes,
                    spill_cap,
                    cfg.buffer_duration_secs,
                    cfg.fps.as_u32(),
                    cfg.width,
                    cfg.height,
                    cfg.audio_bitrate_kbps
                ),
            );
        }
        cfg
    }

    pub fn load_overrides_from_config_files(&mut self) {
        let primary_path = primary_config_save_path();
        if portable_exe_dir().is_none() && !primary_path.exists() {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(exe_dir) = exe.parent() {
                    let legacy = exe_dir.join("clotch_config.toml");
                    if legacy.is_file() && legacy != primary_path {
                        let _io_guard = crate::core::config::CONFIG_IO_LOCK.lock().unwrap_or_else(|p| p.into_inner());
                        if let Some(parent) = primary_path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        if std::fs::copy(&legacy, &primary_path).is_ok() {
                            super::diag::log_line(
                                "CONFIG_MIGRATE",
                                &format!("{} -> {}", legacy.display(), primary_path.display()),
                            );
                        }
                    }
                }
            }
        }
        for path in locate_keybinds_or_config_files() {
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let (migrated, eff, ver) =
                crate::core::config::migrate_legacy_config_str(&content);
            if migrated != content && path == primary_path {
                let _io_guard = crate::core::config::CONFIG_IO_LOCK.lock().unwrap_or_else(|p| p.into_inner());
                let _ = atomic_write_with_backup(&path, &migrated, true);
            }
            let mut current_section: Option<String> = None;
            for line in migrated.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                    continue;
                }
                let header_part = strip_line_comment(trimmed).trim();
                if header_part.starts_with('[') && header_part.ends_with(']') {
                    let sec = header_part[1..header_part.len() - 1]
                        .trim()
                        .to_ascii_lowercase();
                    current_section = Some(sec);
                    continue;
                }
                if !is_accepted_section(current_section.as_deref()) {
                    continue;
                }
                let Some((k, v)) = trimmed.split_once('=') else {
                    continue;
                };
                let key = k.trim().to_lowercase();
                let val = clean_config_value(v);
                if val.is_empty() {
                    continue;
                }
                self.keybinds.apply_key_value(&key, val);
                if let Some(kind_raw) = key.strip_prefix("event_rule_") {
                    let kind = kind_raw.trim().to_ascii_lowercase();
                    if !kind.is_empty() {
                        let parts: Vec<&str> = val.split(',').map(str::trim).collect();
                        if parts.len() == 3 {
                            if let (Ok(pre), Ok(post), Ok(merge)) = (
                                parts[0].parse::<u64>(),
                                parts[1].parse::<u64>(),
                                parts[2].parse::<u64>(),
                            ) {
                                let pre_c = pre.clamp(0, 600_000);
                                let post_c = post.clamp(0, 600_000);
                                let merge_c = merge.clamp(0, 600_000);
                                if let Some(existing) = self
                                    .event_timing_rules
                                    .iter_mut()
                                    .find(|r| r.kind.eq_ignore_ascii_case(&kind))
                                {
                                    existing.pre_roll_ms = pre_c;
                                    existing.post_roll_ms = post_c;
                                    existing.merge_gap_ms = merge_c;
                                } else {
                                    self.event_timing_rules.push(EventKindTimingRule {
                                        kind,
                                        pre_roll_ms: pre_c,
                                        post_roll_ms: post_c,
                                        merge_gap_ms: merge_c,
                                    });
                                }
                            }
                        }
                    }
                    continue;
                }
                match key.as_str() {
                    "schema_version" => {
                        if let Ok(ver) = val.parse::<u32>() {
                            self.schema_version = ver;
                        }
                    }
                    "fps" | "capture_fps" | "recording_fps" => {
                        if let Some(f) = Fps::parse_str(val) {
                            self.fps = f;
                        }
                    }
                    "quality" | "video_quality" | "recording_quality" => {
                        if let Some(q) = Quality::parse_str(val) {
                            self.quality = q;
                        }
                    }
                    "resolution" | "video_resolution" => {
                        if let Some((w, h)) = parse_resolution_pair(val) {
                            self.width = w;
                            self.height = h;
                        }
                    }
                    "width" | "capture_width" => {
                        if let Ok(w) = val.parse::<u32>() {
                            if (64..=7680).contains(&w) {
                                self.width = w & !1;
                            }
                        }
                    }
                    "height" | "capture_height" => {
                        if let Ok(h) = val.parse::<u32>() {
                            if (64..=4320).contains(&h) {
                                self.height = h & !1;
                            }
                        }
                    }
                    "audio" | "audio_mode" => {
                        if let Some(a) = AudioMode::parse_str(val) {
                            self.audio = a;
                        }
                    }
                    "audio_bitrate_kbps" | "audio_bitrate" => {
                        let clean = val.trim_end_matches("kbps").trim_end_matches('k').trim();
                        if let Ok(kbps) = clean.parse::<u32>() {
                            self.audio_bitrate_kbps = kbps.clamp(64, 192);
                        }
                    }
                    "mic_device" | "microphone" | "microphone_device" | "input_device" => {
                        if val.eq_ignore_ascii_case("default")
                            || val.eq_ignore_ascii_case("auto")
                        {
                            self.mic_device = None;
                        } else {
                            self.mic_device = Some(val.to_string());
                        }
                    }
                    "mic_muted" | "mute_mic" | "start_mic_muted" => {
                        self.mic_muted =
                            matches!(val.to_lowercase().as_str(), "true" | "1" | "yes" | "on");
                    }
                    "separate_audio_tracks" | "multi_track_audio" | "split_audio_tracks" => {
                        self.separate_audio_tracks =
                            !matches!(val.to_lowercase().as_str(), "false" | "0" | "no" | "off");
                    }
                    "buffer_duration"
                    | "buffer_duration_secs"
                    | "buffer_secs"
                    | "replay_duration"
                    | "recording_time" => {
                        if let Some(secs) = parse_duration_secs(val) {
                            self.buffer_duration_secs = secs.clamp(5, 7200);
                        }
                    }
                    "direct_clip_duration"
                    | "direct_clip_duration_secs"
                    | "direct_clip_secs" => {
                        if let Some(secs) = parse_duration_secs(val) {
                            self.direct_clip_duration_secs = secs.clamp(3, 3600);
                        }
                    }
                    "pre_roll" | "pre_roll_secs" => {
                        if let Some(secs) = parse_duration_secs(val) {
                            self.pre_roll_secs = secs.clamp(1, 3600);
                        }
                    }
                    "post_roll" | "post_roll_secs" => {
                        if let Some(secs) = parse_duration_secs(val) {
                            self.post_roll_secs = secs.clamp(1, 3600);
                        }
                    }
                    "max_clip_duration_secs" => {
                        if let Some(secs) = parse_duration_secs(val) {
                            self.max_clip_duration_secs = secs.clamp(5, 3600);
                        }
                    }
                    "manual_lookback_secs" => {
                        if let Some(secs) = parse_duration_secs(val) {
                            self.manual_lookback_secs = secs.clamp(1, 600);
                        }
                    }
                    "music_apps" => {
                        let apps: Vec<String> = val
                            .split(',')
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty())
                            .collect();
                        if !apps.is_empty() {
                            self.music_apps = apps;
                        }
                    }
                    "container" | "video_format" | "format" => {
                        if val.eq_ignore_ascii_case("mkv")
                            || val.eq_ignore_ascii_case("matroska")
                        {
                            self.container = Container::Mkv;
                        } else if val.eq_ignore_ascii_case("mp4") {
                            self.container = Container::Mp4;
                        }
                    }
                    "min_free_gb" | "stop_recording_below_gb" => {
                        let clean = val
                            .to_lowercase()
                            .replace("gb", "")
                            .replace("free", "")
                            .trim()
                            .to_string();
                        if let Ok(gb) = clean.parse::<u64>() {
                            self.storage.min_free_gb = gb.clamp(1, 500);
                        }
                    }
                    "publish_folder" | "android_export_folder" => {
                        let cleaned = val.trim().trim_matches('/').to_string();
                        self.storage.publish_folder = if cleaned.is_empty()
                            || cleaned.eq_ignore_ascii_case("none")
                            || cleaned.eq_ignore_ascii_case("off")
                        {
                            String::new()
                        } else {
                            cleaned
                        };
                    }
                    "output_dir" | "clips_dir" | "storage_path" => {
                        if val.eq_ignore_ascii_case("auto") {
                            self.storage.mode = StorageMode::AutoPartition;
                        } else {
                            self.storage.mode = StorageMode::Custom(PathBuf::from(val));
                        }
                    }
                    "low_end_mode" | "eco_mode" | "potato_mode" => {}
                    "share_anonymous_stats"
                    | "privacy_share_anonymous_stats"
                    | "telemetry_enabled"
                    | "analytics_enabled"
                    | "telemetry" => {
                        self.share_anonymous_stats = matches!(
                            val.to_lowercase().as_str(),
                            "true" | "1" | "yes" | "on" | "enabled"
                        );
                    }
                    "appearance" | "theme" | "ui_theme" => {
                        let low = val.trim().to_lowercase();
                        self.appearance = match low.as_str() {
                            "light" => "light".to_string(),
                            "dark" => "dark".to_string(),
                            _ => "system".to_string(),
                        };
                    }
                    "launch_on_startup" | "startup" | "run_at_startup" | "start_with_windows" => {
                        self.launch_on_startup = !matches!(
                            val.trim().to_lowercase().as_str(),
                            "false" | "0" | "no" | "off" | "disabled"
                        );
                    }
                    "capture_policy" | "recording_policy" | "capture_mode" => {
                        if let Some(pol) = CapturePolicy::parse_str(val) {
                            self.capture_policy = pol;
                        }
                    }
                    "diagnostics_enabled" | "diagnostics" => {
                        self.diagnostics_enabled = matches!(
                            val.to_lowercase().as_str(),
                            "true" | "1" | "yes" | "on" | "enabled"
                        );
                    }
                    "auto_clip_visual_detection" | "experimental_hud_pixel" => {
                        self.auto_clip_visual_detection = !matches!(
                            val.to_lowercase().as_str(),
                            "false" | "0" | "no" | "off" | "disabled"
                        );
                    }
                    "async_nonblocking_clip_save" => {
                        self.async_nonblocking_clip_save = !matches!(
                            val.to_lowercase().as_str(),
                            "false" | "0" | "no" | "off" | "disabled"
                        );
                    }
                    "filter_hud_suppression" => {
                        self.filter_hud_suppression = !matches!(
                            val.to_lowercase().as_str(),
                            "false" | "0" | "no" | "off" | "disabled"
                        );
                    }
                    "filter_stats_connected_hud_suppression" => {
                        self.filter_stats_connected_hud_suppression = !matches!(
                            val.to_lowercase().as_str(),
                            "false" | "0" | "no" | "off" | "disabled"
                        );
                    }
                    "filter_presence_in_match_gate" => {
                        self.filter_presence_in_match_gate = !matches!(
                            val.to_lowercase().as_str(),
                            "false" | "0" | "no" | "off" | "disabled"
                        );
                    }
                    "filter_cooldown" => {
                        self.filter_cooldown = !matches!(
                            val.to_lowercase().as_str(),
                            "false" | "0" | "no" | "off" | "disabled"
                        );
                    }
                    "filter_dedup" => {
                        self.filter_dedup = !matches!(
                            val.to_lowercase().as_str(),
                            "false" | "0" | "no" | "off" | "disabled"
                        );
                    }
                    "filter_window_lock" => {
                        self.filter_window_lock = !matches!(
                            val.to_lowercase().as_str(),
                            "false" | "0" | "no" | "off" | "disabled"
                        );
                    }
                    "filter_combat_noise" => {
                        self.filter_combat_noise = !matches!(
                            val.to_lowercase().as_str(),
                            "false" | "0" | "no" | "off" | "disabled"
                        );
                    }
                    "gop_secs" | "keyframe_interval_secs" => {
                        if let Ok(secs) = val.trim().trim_end_matches('s').trim().parse::<u32>() {
                            self.gop_secs = secs.clamp(1, 10);
                        }
                    }
                    "source_latency_hud_ms" => {
                        if let Ok(ms) = val.trim().trim_end_matches("ms").trim().parse::<u64>() {
                            self.source_latency_hud_ms = ms.clamp(0, 15_000);
                        }
                    }
                    "source_latency_sports_hud_ms" => {
                        if let Ok(ms) = val.trim().trim_end_matches("ms").trim().parse::<u64>() {
                            self.source_latency_sports_hud_ms = ms.clamp(0, 20_000);
                        }
                    }
                    "source_latency_log_ms" => {
                        if let Ok(ms) = val.trim().trim_end_matches("ms").trim().parse::<u64>() {
                            self.source_latency_log_ms = ms.clamp(0, 10_000);
                        }
                    }
                    "source_latency_poll_ms" => {
                        if let Ok(ms) = val.trim().trim_end_matches("ms").trim().parse::<u64>() {
                            self.source_latency_poll_ms = ms.clamp(0, 10_000);
                        }
                    }
                    other => {
                        if let Some(target_raw) = other
                            .strip_prefix("source_latency_rule_")
                            .or_else(|| other.strip_prefix("source_latency_"))
                        {
                            let target = target_raw.trim().to_ascii_lowercase();
                            if !target.is_empty() {
                                if let Ok(ms) =
                                    val.trim().trim_end_matches("ms").trim().parse::<u64>()
                                {
                                    self.source_latency_rules
                                        .insert(target, ms.clamp(0, 30_000));
                                }
                            }
                        }
                    }
                }
            }
            self.schema_version = ver;
            if migrated != content {
                self.separate_audio_tracks = eff;
            }
        }
        self.validate();
        super::diag::set_diagnostics_enabled(self.diagnostics_enabled);
        sync_runtime_filter_switches(self);
    }

    pub fn save_to_disk(&self) -> Result<PathBuf, String> {
        let _io_guard = crate::core::config::CONFIG_IO_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mut validated = self.clone();
        validated.validate();

        let target_path = primary_config_save_path();
        let current = std::fs::read_to_string(&target_path).unwrap_or_default();
        let mut preserved_lines: Vec<String> = Vec::new();
        let managed_keys = [
            "schema_version",
            "publish_folder",
            "android_export_folder",
            "fps",
            "capture_fps",
            "recording_fps",
            "quality",
            "video_quality",
            "recording_quality",
            "resolution",
            "video_resolution",
            "width",
            "capture_width",
            "height",
            "capture_height",
            "container",
            "video_format",
            "format",
            "audio",
            "audio_mode",
            "audio_bitrate_kbps",
            "audio_bitrate",
            "mic_device",
            "microphone",
            "microphone_device",
            "input_device",
            "mic_muted",
            "mute_mic",
            "start_mic_muted",
            "separate_audio_tracks",
            "multi_track_audio",
            "split_audio_tracks",
            "buffer_duration",
            "buffer_duration_secs",
            "buffer_secs",
            "replay_duration",
            "recording_time",
            "direct_clip_duration",
            "direct_clip_duration_secs",
            "direct_clip_secs",
            "pre_roll",
            "pre_roll_secs",
            "post_roll",
            "post_roll_secs",
            "max_clip_duration_secs",
            "manual_lookback_secs",
            "music_apps",
            "output_dir",
            "clips_dir",
            "storage_path",
            "min_free_gb",
            "stop_recording_below_gb",
            "low_end_mode",
            "eco_mode",
            "potato_mode",
            "share_anonymous_stats",
            "privacy_share_anonymous_stats",
            "telemetry_enabled",
            "analytics_enabled",
            "telemetry",
            "appearance",
            "theme",
            "ui_theme",
            "launch_on_startup",
            "startup",
            "run_at_startup",
            "start_with_windows",
            "capture_policy",
            "recording_policy",
            "capture_mode",
            "diagnostics_enabled",
            "auto_clip_visual_detection",
            "async_nonblocking_clip_save",
            "filter_hud_suppression",
            "filter_stats_connected_hud_suppression",
            "filter_presence_in_match_gate",
            "filter_cooldown",
            "filter_dedup",
            "filter_window_lock",
            "filter_combat_noise",
            "gop_secs",
            "keyframe_interval_secs",
            "source_latency_hud_ms",
            "source_latency_sports_hud_ms",
            "source_latency_log_ms",
            "source_latency_poll_ms",
            "experimental_hud_pixel",
            "diagnostics",
            "hotkey_replay",
            "replay_keybind",
            "keybind_replay",
            "key_replay",
            "hotkey_direct",
            "hotkey_direct_clip",
            "direct_clip_keybind",
            "keybind_direct",
            "key_direct",
            "hotkey_discord",
            "discord_keybind",
            "keybind_discord",
            "key_discord",
            "hotkey_mic_mute",
            "hotkey_mute",
            "mic_mute_keybind",
            "keybind_mic_mute",
            "key_mic_mute",
        ];

        let mut current_section: Option<String> = None;
        for line in current.lines() {
            let trimmed = line.trim();
            let header_part = strip_line_comment(trimmed).trim();
            if header_part.starts_with('[') && header_part.ends_with(']') {
                let sec = header_part[1..header_part.len() - 1]
                    .trim()
                    .to_ascii_lowercase();
                current_section = Some(sec);
                preserved_lines.push(line.to_string());
                continue;
            }
            if !trimmed.is_empty()
                && !trimmed.starts_with('#')
                && !trimmed.starts_with(';')
                && is_accepted_section(current_section.as_deref())
            {
                if let Some((k, _)) = trimmed.split_once('=') {
                    let key_low = k.trim().to_lowercase();
                    if managed_keys.contains(&key_low.as_str())
                        || key_low.starts_with("event_rule_")
                        || key_low.starts_with("source_latency_")
                    {
                        continue;
                    }
                }
            }
            preserved_lines.push(line.to_string());
        }

        while preserved_lines
            .first()
            .is_some_and( |l| l.trim().is_empty())
        {
            preserved_lines.remove(0);
        }

        let qual_str = match validated.quality {
            Quality::Low => "low",
            Quality::Medium => "medium",
            Quality::High => "high",
            Quality::Lossless => "lossless",
        };
        let audio_str = match validated.audio {
            AudioMode::None => "none",
            AudioMode::SystemOnly => "system_only",
            AudioMode::MicOnly => "mic_only",
            AudioMode::Both => "both",
        };
        let mic_str = validated.mic_device.as_deref().unwrap_or("default");
        let out_dir_str = match &validated.storage.mode {
            StorageMode::AutoPartition => "auto".to_string(),
            StorageMode::Custom(p) => p.to_string_lossy().to_string(),
        };
        let container_str = validated.container.extension();
        let music_apps_str = validated.music_apps.join(", ");

        let mut out: Vec<String> = Vec::new();
        out.push(format!("schema_version = {}", validated.schema_version));
        out.push(format!(
            "share_anonymous_stats = {}",
            validated.share_anonymous_stats
        ));
        out.push(format!("appearance = \"{}\"", validated.appearance.replace('"', "")));
        out.push(format!("launch_on_startup = {}", validated.launch_on_startup));
        out.push(format!("fps = {}", validated.fps.as_u32()));
        out.push(format!("quality = \"{qual_str}\""));
        out.push(format!("width = {}", validated.width));
        out.push(format!("height = {}", validated.height));
        out.push(format!("container = \"{container_str}\""));
        out.push(format!("audio_mode = \"{audio_str}\""));
        out.push(format!(
            "audio_bitrate_kbps = {}",
            validated.audio_bitrate_kbps
        ));
        out.push(format!("mic_device = \"{}\"", mic_str.replace('"', "")));
        out.push(format!("mic_muted = {}", validated.mic_muted));
        out.push(format!(
            "separate_audio_tracks = {}",
            validated.separate_audio_tracks
        ));
        out.push(format!(
            "buffer_duration_secs = {}",
            validated.buffer_duration_secs
        ));
        out.push(format!(
            "direct_clip_duration_secs = {}",
            validated.direct_clip_duration_secs
        ));
        out.push(format!("pre_roll_secs = {}", validated.pre_roll_secs));
        out.push(format!("post_roll_secs = {}", validated.post_roll_secs));
        out.push(format!(
            "max_clip_duration_secs = {}",
            validated.max_clip_duration_secs
        ));
        out.push(format!(
            "manual_lookback_secs = {}",
            validated.manual_lookback_secs
        ));
        out.push(format!(
            "music_apps = \"{}\"",
            music_apps_str.replace('"', "")
        ));
        for rule in &validated.event_timing_rules {
            out.push(format!(
                "event_rule_{} = \"{},{},{}\"",
                rule.kind.trim().to_ascii_lowercase(),
                rule.pre_roll_ms,
                rule.post_roll_ms,
                rule.merge_gap_ms
            ));
        }
        out.push(format!(
            "output_dir = \"{}\"",
            out_dir_str.replace('\\', "/").replace('"', "")
        ));
        out.push(format!("min_free_gb = {}", validated.storage.min_free_gb));
        out.push(format!(
            "publish_folder = \"{}\"",
            validated.storage.publish_folder.replace('"', "")
        ));
        out.push(format!(
            "capture_policy = \"{}\"",
            validated.capture_policy.as_str()
        ));
        out.push(format!(
            "diagnostics_enabled = {}",
            validated.diagnostics_enabled
        ));
        out.push(format!(
            "auto_clip_visual_detection = {}",
            validated.auto_clip_visual_detection
        ));
        out.push(format!(
            "async_nonblocking_clip_save = {}",
            validated.async_nonblocking_clip_save
        ));
        out.push(format!(
            "filter_hud_suppression = {}",
            validated.filter_hud_suppression
        ));
        out.push(format!(
            "filter_stats_connected_hud_suppression = {}",
            validated.filter_stats_connected_hud_suppression
        ));
        out.push(format!(
            "filter_presence_in_match_gate = {}",
            validated.filter_presence_in_match_gate
        ));
        out.push(format!(
            "filter_cooldown = {}",
            validated.filter_cooldown
        ));
        out.push(format!(
            "filter_dedup = {}",
            validated.filter_dedup
        ));
        out.push(format!(
            "filter_window_lock = {}",
            validated.filter_window_lock
        ));
        out.push(format!(
            "filter_combat_noise = {}",
            validated.filter_combat_noise
        ));
        out.push(format!("gop_secs = {}", validated.gop_secs));
        out.push(format!(
            "source_latency_hud_ms = {}",
            validated.source_latency_hud_ms
        ));
        out.push(format!(
            "source_latency_sports_hud_ms = {}",
            validated.source_latency_sports_hud_ms
        ));
        out.push(format!(
            "source_latency_log_ms = {}",
            validated.source_latency_log_ms
        ));
        out.push(format!(
            "source_latency_poll_ms = {}",
            validated.source_latency_poll_ms
        ));
        for (rule_key, ms) in &validated.source_latency_rules {
            let clean_key = rule_key.trim().to_ascii_lowercase();
            if !clean_key.is_empty() {
                out.push(format!("source_latency_rule_{clean_key} = {ms}"));
            }
        }
        sync_runtime_filter_switches(&validated);
        out.push(format!(
            "hotkey_replay = \"{}\"",
            validated.keybinds.replay_clip.label
        ));
        out.push(format!(
            "hotkey_direct = \"{}\"",
            validated.keybinds.direct_clip.label
        ));
        out.push(format!(
            "hotkey_discord = \"{}\"",
            validated.keybinds.discord_clip.label
        ));
        out.push(format!(
            "hotkey_mic_mute = \"{}\"",
            validated.keybinds.mic_mute.label
        ));

        if !preserved_lines.is_empty() {
            out.push(String::new());
            out.extend(preserved_lines);
        }

        let mut final_body = out.join("\n");
        if !final_body.ends_with('\n') {
            final_body.push('\n');
        }
        atomic_write_with_backup(&target_path, &final_body, false)?;

        Ok(target_path)
    }
}

impl RecorderConfig {
    pub fn timing_rule_for_kind(&self, event_kind: &str) -> EventKindTimingRule {
        let trimmed = event_kind.trim().to_ascii_lowercase();
        let canonical_tag =
            crate::clips::CanonicalHighlightKind::from_event_kind(&trimmed).as_tag();
        if trimmed == "manual" || canonical_tag == "manual" {
            return EventKindTimingRule {
                kind: "manual".to_string(),
                pre_roll_ms: self.buffer_duration_secs.clamp(5, 7200).saturating_mul(1000),
                post_roll_ms: 0,
                merge_gap_ms: 15_000,
            };
        }
        if let Some(exact) = self
            .event_timing_rules
            .iter()
            .find(|r| r.kind.eq_ignore_ascii_case(&trimmed))
        {
            return exact.clone();
        }
        if let Some(by_tag) = self
            .event_timing_rules
            .iter()
            .find(|r| r.kind.eq_ignore_ascii_case(canonical_tag))
        {
            return by_tag.clone();
        }
        EventKindTimingRule {
            kind: canonical_tag.to_string(),
            pre_roll_ms: self.pre_roll_secs.max(1).saturating_mul(1000),
            post_roll_ms: self.post_roll_secs.max(1).saturating_mul(1000),
            merge_gap_ms: 25_000,
        }
    }

    pub fn pre_roll_ms_for(&self, event_kind: &str) -> u64 {
        self.timing_rule_for_kind(event_kind).pre_roll_ms
    }

    pub fn post_roll_ms_for(&self, event_kind: &str) -> u64 {
        self.timing_rule_for_kind(event_kind).post_roll_ms
    }

    pub fn merge_gap_ms_for(&self, event_kind: &str) -> u64 {
        self.timing_rule_for_kind(event_kind).merge_gap_ms
    }

    pub fn max_clip_duration_ms(&self) -> u64 {
        self.max_clip_duration_secs.max(5).saturating_mul(1000)
    }

    pub fn manual_lookback_ms(&self) -> u64 {
        self.manual_lookback_secs.max(1).saturating_mul(1000)
    }

    pub fn source_latency_ms_for(
        &self,
        game: &str,
        source: &str,
        via: &str,
        is_hud: bool,
        kind: &str,
    ) -> u64 {
        let k_low = kind.trim().to_ascii_lowercase();
        if k_low.is_empty()
            || k_low.starts_with("manual.")
            || k_low.starts_with("round.")
            || k_low.starts_with("match.")
            || k_low.starts_with("presence.")
            || k_low.starts_with("source.")
            || k_low.starts_with("game.")
            || k_low.starts_with("discord.")
            || k_low.starts_with("stats.")
        {
            return 0;
        }

        let canon_game = crate::games::canonical_game_key(game);
        let src_low = source.trim().to_ascii_lowercase();
        let via_low = via.trim().to_ascii_lowercase();

        for candidate in [
            format!("{canon_game}:{src_low}"),
            format!("{canon_game}:{via_low}"),
            format!("{canon_game}_{src_low}"),
            format!("{canon_game}_{via_low}"),
            canon_game.clone(),
            src_low.clone(),
            via_low.clone(),
        ] {
            if !candidate.trim_matches([':', '_']).is_empty() {
                if let Some(&ms) = self.source_latency_rules.get(&candidate) {
                    return ms.min(30_000);
                }
            }
        }

        let is_sports = matches!(
            canon_game.as_str(),
            "rocket_league" | "ea_sports_fc" | "fc25" | "fc26" | "fc27" | "efootball"
        ) || k_low.contains(".goal")
            || k_low == "player.save";

        if is_hud || via_low.starts_with("hud") || src_low.contains("hud") {
            if is_sports {
                self.source_latency_sports_hud_ms.min(20_000)
            } else {
                self.source_latency_hud_ms.min(15_000)
            }
        } else if via_low.contains("presence") || src_low.contains("presence") {
            2_500
        } else if via_low.contains("log")
            || src_low == "log"
            || src_low.ends_with("_log")
            || src_low.contains("tail")
        {
            self.source_latency_log_ms.min(10_000)
        } else if via_low.contains("poll")
            || via_low.contains("api")
            || src_low.contains("stats")
            || src_low.contains("live_client")
            || src_low.contains("liveclient")
            || src_low == "gsi"
            || src_low.contains("gsi")
            || src_low.contains("api")
            || src_low.contains("poll")
            || src_low.contains("_hybrid")
        {
            self.source_latency_poll_ms.min(10_000)
        } else {
            0
        }
    }

    pub fn is_async_nonblocking_clip_save_enabled(&self) -> bool {
        self.async_nonblocking_clip_save
            && !matches!(
                std::env::var("CLOTCH_DISABLE_ASYNC_SAVE").ok().as_deref(),
                Some("1" | "true" | "TRUE")
            )
    }
}

impl Default for RecorderConfig {
    fn default() -> Self {
        Self {
            schema_version: crate::core::config::CURRENT_CONFIG_SCHEMA_VERSION,
            fps: Fps::Fps60,
            quality: Quality::High,
            container: Container::Mp4,
            audio: AudioMode::Both,
            audio_bitrate_kbps: 128,
            mic_device: None,
            mic_muted: false,
            separate_audio_tracks: true,
            pre_roll_secs: 14,
            post_roll_secs: 10,
            max_clip_duration_secs: default_max_clip_duration_secs(),
            manual_lookback_secs: default_manual_lookback_secs(),
            event_timing_rules: default_event_timing_rules(),
            storage: StorageConfig::default(),
            buffer_duration_secs: 90,
            direct_clip_duration_secs: 15,
            width: 1920,
            height: 1080,
            keybinds: KeybindsConfig::default(),
            share_anonymous_stats: true,
            appearance: default_appearance(),
            launch_on_startup: default_launch_on_startup(),
            capture_policy: CapturePolicy::DesktopAlways,
            music_apps: default_music_apps(),
            diagnostics_enabled: false,
            auto_clip_visual_detection: true,
            async_nonblocking_clip_save: true,
            filter_hud_suppression: true,
            filter_stats_connected_hud_suppression: true,
            filter_presence_in_match_gate: true,
            filter_cooldown: true,
            filter_dedup: true,
            filter_window_lock: true,
            filter_combat_noise: true,
            privacy_consent_decided: false,
            include_estimated_stats: true,
            scale_mode: super::geometry::ScaleMode::PreserveAspectFit,
            gop_secs: default_gop_secs(),
            source_latency_hud_ms: default_source_latency_hud_ms(),
            source_latency_sports_hud_ms: default_source_latency_sports_hud_ms(),
            source_latency_log_ms: default_source_latency_log_ms(),
            source_latency_poll_ms: default_source_latency_poll_ms(),
            source_latency_rules: BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod latency_tests {
    use super::*;

    #[test]
    fn test_source_latency_config_rules_and_tiers() {
        let mut cfg = RecorderConfig::default();
        assert_eq!(cfg.source_latency_hud_ms, 700);
        assert_eq!(cfg.source_latency_sports_hud_ms, 3500);
        assert_eq!(cfg.source_latency_log_ms, 350);
        assert_eq!(cfg.source_latency_poll_ms, 250);

        assert_eq!(
            cfg.source_latency_ms_for("valorant", "valorant_hud", "hud_banner", true, "player.kill"),
            700
        );
        assert_eq!(
            cfg.source_latency_ms_for("rocket_league", "hud_sampler", "hud_banner", true, "sport.goal"),
            3500
        );
        assert_eq!(
            cfg.source_latency_ms_for("valorant", "log", "log", false, "player.kill"),
            350
        );
        assert_eq!(
            cfg.source_latency_ms_for("rocket_league", "stats_api", "stats_api", false, "sport.goal"),
            250
        );
        assert_eq!(
            cfg.source_latency_ms_for("valorant", "hotkey", "", false, "manual.clip"),
            0
        );

        cfg.source_latency_rules
            .insert("rocket_league".to_string(), 4200);
        assert_eq!(
            cfg.source_latency_ms_for("rocket_league", "hud_sampler", "hud_banner", true, "sport.goal"),
            4200
        );
    }

    #[test]
    fn test_filter_switches_defaults_and_serde() {
        let cfg = RecorderConfig::default();
        assert!(cfg.filter_hud_suppression);
        assert!(cfg.filter_stats_connected_hud_suppression);
        assert!(cfg.filter_presence_in_match_gate);
        assert!(cfg.filter_cooldown);
        assert!(cfg.filter_dedup);
        assert!(cfg.filter_window_lock);
        assert!(cfg.filter_combat_noise);

        let mut mod_cfg = cfg.clone();
        mod_cfg.filter_hud_suppression = false;
        mod_cfg.filter_stats_connected_hud_suppression = false;
        mod_cfg.filter_presence_in_match_gate = false;
        mod_cfg.filter_cooldown = false;
        mod_cfg.filter_dedup = false;
        mod_cfg.filter_window_lock = false;
        mod_cfg.filter_combat_noise = false;
        let json_str = serde_json::to_string(&mod_cfg).expect("serialize RecorderConfig");
        let back: RecorderConfig = serde_json::from_str(&json_str).expect("deserialize RecorderConfig");
        assert!(!back.filter_hud_suppression);
        assert!(!back.filter_stats_connected_hud_suppression);
        assert!(!back.filter_presence_in_match_gate);
        assert!(!back.filter_cooldown);
        assert!(!back.filter_dedup);
        assert!(!back.filter_window_lock);
        assert!(!back.filter_combat_noise);

        let mut gop_cfg = RecorderConfig::default();
        assert_eq!(gop_cfg.gop_secs, 2);
        gop_cfg.gop_secs = 0;
        gop_cfg.validate();
        assert_eq!(gop_cfg.gop_secs, 1);
        gop_cfg.gop_secs = 99;
        gop_cfg.validate();
        assert_eq!(gop_cfg.gop_secs, 10);
    }
}