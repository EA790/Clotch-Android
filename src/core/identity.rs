#![allow(dead_code, unused_imports)]
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalLauncherIdentity {
    pub launcher: String,
    pub display_id: String,
    pub account_id: String,
    pub region_or_tag: String,
    pub online_status: String,
}

fn is_roman_numeral_token(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "i" | "ii" | "iii" | "iv" | "v" | "vi" | "vii" | "viii" | "ix" | "x"
            | "xi" | "xii" | "xiii" | "xiv" | "xv" | "xvi" | "xvii" | "xviii" | "xix" | "xx"
    )
}

pub fn clean_raw_telemetry_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let last_seg = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .trim();
    let lower_seg = last_seg.to_ascii_lowercase();
    let stripped_prefix = [
        "de_", "cs_", "ar_", "dz_", "mp_", "wz_", "zm_", "cp_", "pl_", "koth_", "ctf_",
    ]
    .iter()
    .find_map(|p| {
        if lower_seg.starts_with(p) && last_seg.len() > p.len() {
            Some(&last_seg[p.len()..])
        } else {
            None
        }
    })
    .unwrap_or(last_seg);
    let lower_stripped = stripped_prefix.to_ascii_lowercase();
    match lower_stripped.as_str() {
        "dust2" | "dust_2" | "dust_ii" | "dustii" => return "Dust II".to_string(),
        "cbble" | "cobblestone" => return "Cobblestone".to_string(),
        "ssg08" => return "SSG 08".to_string(),
        "m4a1_silencer" => return "M4A1-S".to_string(),
        "usp_silencer" => return "USP-S".to_string(),
        _ => {}
    }

    let mut words: Vec<String> = Vec::new();
    for raw_token in stripped_prefix
        .split(|c: char| c == '_' || c == '-' || c.is_whitespace())
        .filter(|w| !w.is_empty())
    {
        let token_low = raw_token.to_ascii_lowercase();
        if is_roman_numeral_token(&token_low) && (raw_token.len() > 1 || !words.is_empty()) {
            words.push(raw_token.to_ascii_uppercase());
            continue;
        }
        let digit_idx = raw_token
            .char_indices()
            .find(|&(i, c)| {
                i > 0
                    && c.is_ascii_digit()
                    && raw_token[..i].chars().all(|ch| ch.is_ascii_alphabetic())
            })
            .map(|(i, _)| i);
        if let Some(split_at) = digit_idx {
            let alpha_part = &raw_token[..split_at];
            let num_part = &raw_token[split_at..];
            if alpha_part.eq_ignore_ascii_case("dust") && num_part == "2" {
                words.push("Dust".to_string());
                words.push("II".to_string());
                continue;
            }
        }
        let mut chars = raw_token.chars();
        if let Some(first) = chars.next() {
            let mut formatted = first.to_uppercase().collect::<String>();
            let rest = chars.as_str();
            if rest
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && raw_token.len() <= 4
                && raw_token.chars().any(|c| c.is_ascii_digit())
            {
                formatted.push_str(rest);
            } else {
                formatted.push_str(&rest.to_lowercase());
            }
            words.push(formatted);
        }
    }
    words.join(" ")
}

pub fn resolve_local_identities_path() -> PathBuf {
    crate::core::config::unified_data_dir().join("local_identities.cbin")
}

pub fn persist_cached_launcher_identity(mut identity: LocalLauncherIdentity) {
    if identity.display_id.trim().is_empty() {
        return;
    }
    if identity.account_id.len() > 6 && !identity.account_id.starts_with("***") {
        let suffix = &identity.account_id[identity.account_id.len() - 4..];
        identity.account_id = format!("***{suffix}");
    }
    let path = resolve_local_identities_path();
    let mut list: Vec<LocalLauncherIdentity> = crate::core::config::read_compressed_app_data(&path)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if let Some(existing) = list
        .iter_mut()
        .find(|x| x.launcher.eq_ignore_ascii_case(&identity.launcher))
    {
        if *existing == identity {
            return;
        }
        *existing = identity;
    } else {
        list.push(identity);
    }
    if let Ok(body) = serde_json::to_string(&list) {
        let _ = crate::core::config::write_compressed_app_data(&path, &body);
    }
}

fn read_file_tail_utf8(path: &Path, max_bytes: u64) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len > max_bytes {
        let _ = f.seek(SeekFrom::Start(len - max_bytes));
    }
    let mut buf = Vec::with_capacity((len.min(max_bytes)) as usize);
    f.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn file_mtime_secs(path: &Path) -> u64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn steam_loginusers_candidates() -> &'static Vec<PathBuf> {
    static CANDIDATES: OnceLock<Vec<PathBuf>> = OnceLock::new();
    CANDIDATES.get_or_init(|| {
        let mut candidates = Vec::new();
        for key in ["ProgramFiles(x86)", "ProgramFiles"] {
            if let Some(p) = std::env::var_os(key) {
                candidates.push(PathBuf::from(p).join("Steam/config/loginusers.vdf"));
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            let h = PathBuf::from(home);
            candidates.push(h.join(".local/share/Steam/config/loginusers.vdf"));
            candidates.push(h.join(".steam/steam/config/loginusers.vdf"));
        }
        for drive in ["C", "D", "E", "F"] {
            candidates.push(PathBuf::from(format!(
                r"{drive}:\Program Files (x86)\Steam\config\loginusers.vdf"
            )));
            candidates.push(PathBuf::from(format!(r"{drive}:\Steam\config\loginusers.vdf")));
        }
        candidates
    })
}

pub fn compute_identity_files_fingerprint() -> u64 {
    let mut hasher = DefaultHasher::new();
    let hash_path = |p: &Path, h: &mut DefaultHasher| {
        if let Ok(md) = std::fs::metadata(p) {
            md.len().hash(h);
            if let Ok(mt) = md.modified() {
                if let Ok(dur) = mt.duration_since(UNIX_EPOCH) {
                    dur.as_millis().hash(h);
                }
            }
        }
    };

    hash_path(&resolve_local_identities_path(), &mut hasher);
    for steam_p in steam_loginusers_candidates() {
        if steam_p.is_file() {
            hash_path(steam_p, &mut hasher);
            break;
        }
    }
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        let base = PathBuf::from(local_appdata);
        hash_path(&base.join("Riot Games/Riot Client/Config/lockfile"), &mut hasher);
        hash_path(
            &base.join("Riot Games/Riot Client/Data/RiotGamesPrivateSettings.yaml"),
            &mut hasher,
        );
        hash_path(
            &base.join("EpicGamesLauncher/Saved/Config/Windows/GameUserSettings.ini"),
            &mut hasher,
        );
        hash_path(
            &base.join("EpicGamesLauncher/Saved/Logs/EpicGamesLauncher.log"),
            &mut hasher,
        );
        hash_path(&base.join("ElectronicArts/EA Desktop/Logs"), &mut hasher);
        hash_path(&base.join("Ubisoft Game Launcher/settings.yml"), &mut hasher);
        hash_path(&base.join("Ubisoft Game Launcher/users.dat"), &mut hasher);
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let base = PathBuf::from(appdata);
        hash_path(&base.join("Battle.net/Battle.net.config"), &mut hasher);
    }
    hasher.finish()
}

pub fn check_identity_files_changed(last_fingerprint: &mut u64) -> bool {
    let current = compute_identity_files_fingerprint();
    if *last_fingerprint == 0 {
        *last_fingerprint = current;
        return false;
    }
    if current != *last_fingerprint {
        *last_fingerprint = current;
        true
    } else {
        false
    }
}

pub fn discover_steam_local_identity_sync() -> Option<LocalLauncherIdentity> {
    static BLOCK_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static KV_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let block_re = BLOCK_RE
        .get_or_init(|| Regex::new(r#""(7656[0-9]{13})"\s*\{([^}]+)\}"#).ok())
        .as_ref()?;
    let kv_re = KV_RE
        .get_or_init(|| Regex::new(r#""([A-Za-z0-9_]+)"\s+"([^"]*)""#).ok())
        .as_ref()?;

    for path in steam_loginusers_candidates() {
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        let mut best_persona = String::new();
        let mut best_steamid = String::new();
        let mut best_account = String::new();
        let mut best_score = -1i64;

        for caps in block_re.captures_iter(&content) {
            let sid = caps.get(1).map_or("", |m| m.as_str());
            let body = caps.get(2).map_or("", |m| m.as_str());
            let mut persona = String::new();
            let mut account = String::new();
            let mut most_recent = false;
            let mut auto_login = false;
            let mut ts = 0i64;
            for kv in kv_re.captures_iter(body) {
                let k = kv.get(1).map_or("", |m| m.as_str());
                let v = kv.get(2).map_or("", |m| m.as_str());
                if k.eq_ignore_ascii_case("PersonaName") {
                    persona = v.to_string();
                } else if k.eq_ignore_ascii_case("AccountName") {
                    account = v.to_string();
                } else if k.eq_ignore_ascii_case("MostRecent") && v == "1" {
                    most_recent = true;
                } else if k.eq_ignore_ascii_case("AllowAutoLogin") && v == "1" {
                    auto_login = true;
                } else if k.eq_ignore_ascii_case("Timestamp") {
                    ts = v.parse::<i64>().unwrap_or(0);
                }
            }
            let score = (if most_recent { 1_000_000_000_000 } else { 0 })
                + (if auto_login { 500_000_000_000 } else { 0 })
                + ts;
            if !persona.is_empty() && score > best_score {
                best_score = score;
                best_persona = persona;
                best_steamid = sid.to_string();
                best_account = account;
            }
        }
        if !best_persona.is_empty() {
            return Some(LocalLauncherIdentity {
                launcher: "Steam".to_string(),
                display_id: best_persona,
                account_id: best_steamid,
                region_or_tag: if best_account.is_empty() {
                    "Local VDF".to_string()
                } else {
                    best_account
                },
                online_status: "Verified Local".to_string(),
            });
        }
    }
    None
}

pub fn discover_riot_local_identity_sync() -> Option<LocalLauncherIdentity> {
    let cached_path = resolve_local_identities_path();
    if let Some(raw) = crate::core::config::read_compressed_app_data(&cached_path) {
        if let Ok(list) = serde_json::from_str::<Vec<LocalLauncherIdentity>>(&raw) {
            if let Some(found) = list.into_iter().find(|x| {
                x.launcher.eq_ignore_ascii_case("Riot Games")
                    && !x.display_id.is_empty()
                    && !x.display_id.starts_with("Valorant#")
            }) {
                return Some(found);
            }
        }
    }
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        let legacy_path = PathBuf::from(local_appdata)
            .join("Clotch")
            .join("local_identities.json");
        if let Ok(raw) = std::fs::read_to_string(&legacy_path) {
            if let Ok(list) = serde_json::from_str::<Vec<LocalLauncherIdentity>>(&raw) {
                if let Some(found) = list.into_iter().find(|x| {
                    x.launcher.eq_ignore_ascii_case("Riot Games")
                        && !x.display_id.is_empty()
                        && !x.display_id.starts_with("Valorant#")
                }) {
                    persist_cached_launcher_identity(found.clone());
                    return Some(found);
                }
            }
        }
    }
    None
}

pub fn discover_epic_local_identity_sync() -> Option<LocalLauncherIdentity> {
    static RL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static FN_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static EPIC_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let mut candidates: Vec<(u64, &'static str, PathBuf)> = Vec::new();
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        let base = PathBuf::from(&local_appdata);
        let epic_ini = base.join("EpicGamesLauncher/Saved/Config/Windows/GameUserSettings.ini");
        if epic_ini.is_file() {
            candidates.push((file_mtime_secs(&epic_ini), "ini", epic_ini));
        }
        let epic_log = base.join("EpicGamesLauncher/Saved/Logs/EpicGamesLauncher.log");
        if epic_log.is_file() {
            candidates.push((file_mtime_secs(&epic_log), "epic_log", epic_log));
        }
        let fn_log = base.join("FortniteGame/Saved/Logs/FortniteGame.log");
        if fn_log.is_file() {
            candidates.push((file_mtime_secs(&fn_log), "fn_log", fn_log));
        }
    }
    if let Some(user_profile) = std::env::var_os("USERPROFILE") {
        let rl_log = PathBuf::from(&user_profile)
            .join("Documents/My Games/Rocket League/TAGame/Logs/Launch.log");
        if rl_log.is_file() {
            candidates.push((file_mtime_secs(&rl_log), "rl_log", rl_log));
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));

    for (_, kind, path) in candidates {
        let Some(content) = read_file_tail_utf8(&path, 96 * 1024) else {
            continue;
        };
        match kind {
            "rl_log" => {
                let re = RL_RE.get_or_init(|| Regex::new(r#"PlayerName="([^"]+)""#).ok());
                if let Some(name) = re
                    .as_ref()
                    .and_then(|r| r.captures_iter(&content).last())
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().trim().to_string())
                    .filter(|s| !s.is_empty())
                {
                    return Some(LocalLauncherIdentity {
                        launcher: "Epic Games".to_string(),
                        display_id: name,
                        account_id: String::new(),
                        region_or_tag: "Rocket League".to_string(),
                        online_status: "Verified Local".to_string(),
                    });
                }
            }
            "fn_log" => {
                let re = FN_RE.get_or_init(|| {
                    Regex::new(r"DisplayName=\[?([A-Za-z0-9_.-]{3,24})\]?").ok()
                });
                if let Some(name) = re
                    .as_ref()
                    .and_then(|r| r.captures_iter(&content).last())
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().trim().to_string())
                    .filter(|s| !s.is_empty())
                {
                    return Some(LocalLauncherIdentity {
                        launcher: "Epic Games".to_string(),
                        display_id: name,
                        account_id: String::new(),
                        region_or_tag: "Fortnite".to_string(),
                        online_status: "Verified Local".to_string(),
                    });
                }
            }
            _ => {
                let re = EPIC_RE.get_or_init(|| {
                    Regex::new(r#"(?i)(?:DisplayName|UserName)[=:\s"\[]+([A-Za-z0-9_.-]{3,28})"#)
                        .ok()
                });
                if let Some(name) = re
                    .as_ref()
                    .and_then(|r| r.captures_iter(&content).last())
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().trim().to_string())
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
                {
                    return Some(LocalLauncherIdentity {
                        launcher: "Epic Games".to_string(),
                        display_id: name,
                        account_id: String::new(),
                        region_or_tag: "Epic Launcher".to_string(),
                        online_status: "Verified Local".to_string(),
                    });
                }
            }
        }
    }
    None
}

pub fn discover_ea_local_identity_sync() -> Option<LocalLauncherIdentity> {
    static EA_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let name_re = EA_RE.get_or_init(|| {
        Regex::new(r#"(?i)(?:personaName|eaId|displayName|userId)["\s:=]+([A-Za-z0-9_.-]{3,28})"#)
            .ok()
    });
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        let base = PathBuf::from(&local_appdata);
        let ea_logs_dir = base.join("ElectronicArts/EA Desktop/Logs");
        if let Ok(rd) = std::fs::read_dir(&ea_logs_dir) {
            let mut files: Vec<(u64, PathBuf)> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .map(|p| (file_mtime_secs(&p), p))
                .collect();
            files.sort_by(|a, b| b.0.cmp(&a.0));
            for (_, p) in files.into_iter().take(6) {
                if let Some(content) = read_file_tail_utf8(&p, 64 * 1024) {
                    if let Some(name) = name_re
                        .as_ref()
                        .and_then(|re| re.captures_iter(&content).last())
                        .and_then(|c| c.get(1))
                        .map(|m| m.as_str().trim().to_string())
                        .filter(|s| {
                            !s.is_empty()
                                && !s.eq_ignore_ascii_case("null")
                                && !s.eq_ignore_ascii_case("true")
                                && !s.chars().all(|c| c.is_ascii_digit())
                        })
                    {
                        return Some(LocalLauncherIdentity {
                            launcher: "EA App".to_string(),
                            display_id: name,
                            account_id: String::new(),
                            region_or_tag: "EA Desktop".to_string(),
                            online_status: "Verified Local".to_string(),
                        });
                    }
                }
            }
        }
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let origin_dir = PathBuf::from(appdata).join("Origin");
        if let Ok(rd) = std::fs::read_dir(&origin_dir) {
            for entry in rd.flatten() {
                if let Some(content) = read_file_tail_utf8(&entry.path(), 64 * 1024) {
                    if let Some(name) = name_re
                        .as_ref()
                        .and_then(|re| re.captures_iter(&content).last())
                        .and_then(|c| c.get(1))
                        .map(|m| m.as_str().trim().to_string())
                        .filter(|s| !s.is_empty())
                    {
                        return Some(LocalLauncherIdentity {
                            launcher: "EA App".to_string(),
                            display_id: name,
                            account_id: String::new(),
                            region_or_tag: "Origin Config".to_string(),
                            online_status: "Verified Local".to_string(),
                        });
                    }
                }
            }
        }
    }
    None
}

pub fn discover_ubisoft_local_identity_sync() -> Option<LocalLauncherIdentity> {
    static UBI_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let name_re = UBI_RE.get_or_init(|| {
        Regex::new(r#"(?i)(?:username|name|account_name)\s*:\s*"?([A-Za-z0-9_.-]{3,28})"#).ok()
    });
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        let ubi_settings =
            PathBuf::from(&local_appdata).join("Ubisoft Game Launcher/settings.yml");
        if let Some(content) = read_file_tail_utf8(&ubi_settings, 64 * 1024) {
            if let Some(name) = name_re
                .as_ref()
                .and_then(|re| re.captures_iter(&content).last())
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().trim().to_string())
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("true"))
            {
                return Some(LocalLauncherIdentity {
                    launcher: "Ubisoft".to_string(),
                    display_id: name,
                    account_id: String::new(),
                    region_or_tag: "Ubisoft Connect".to_string(),
                    online_status: "Verified Local".to_string(),
                });
            }
        }
    }
    None
}

pub fn discover_battlenet_local_identity_sync() -> Option<LocalLauncherIdentity> {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let bnet_cfg = PathBuf::from(appdata).join("Battle.net/Battle.net.config");
        if let Ok(content) = std::fs::read_to_string(&bnet_cfg) {
            if let Ok(val) = serde_json::from_str::<Value>(&content) {
                if let Some(saved) = val
                    .pointer("/Client/SavedAccountNames")
                    .and_then(Value::as_str)
                    .and_then(|s| s.split(',').next())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let display = saved.split('@').next().unwrap_or(saved).to_string();
                    return Some(LocalLauncherIdentity {
                        launcher: "Battle.net".to_string(),
                        display_id: display,
                        account_id: String::new(),
                        region_or_tag: "Local Config".to_string(),
                        online_status: "Verified Local".to_string(),
                    });
                }
            }
        }
    }
    None
}

pub fn discover_all_local_identities() -> Vec<LocalLauncherIdentity> {
    let mut out = Vec::new();
    if let Some(riot) = discover_riot_local_identity_sync() {
        out.push(riot);
    }
    if let Some(steam) = discover_steam_local_identity_sync() {
        out.push(steam);
    }
    if let Some(epic) = discover_epic_local_identity_sync() {
        out.push(epic);
    }
    if let Some(ea) = discover_ea_local_identity_sync() {
        out.push(ea);
    }
    if let Some(ubi) = discover_ubisoft_local_identity_sync() {
        out.push(ubi);
    }
    if let Some(bnet) = discover_battlenet_local_identity_sync() {
        out.push(bnet);
    }
    out
}

pub fn resolve_identity_for_game(
    game: &str,
    identities: &[LocalLauncherIdentity],
) -> Option<String> {
    let g_low = game.trim().to_ascii_lowercase();
    let preferred_launchers: &[&str] = match g_low.as_str() {
        "valorant" | "lol" | "league_of_legends" | "league of legends" => &["Riot Games"],
        "cs2" | "counter-strike 2" | "dota2" | "dota 2" => &["Steam"],
        "fortnite" | "rocket_league" | "rocket league" => &["Epic Games", "Epic / RL", "Steam"],
        "fc26" | "fc27" | "battlefield" | "ea sports fc" => &["EA App", "Steam"],
        "apex_legends" | "apex legends" => &["Steam", "EA App"],
        "rainbow_six_siege" | "rainbow six siege" | "r6" => &["Ubisoft", "Steam"],
        "overwatch2" | "overwatch 2" | "warzone" | "call_of_duty" | "cod" => {
            &["Battle.net", "Steam"]
        }
        "efootball" | "pubg" | "arc_raiders" | "the_finals" | "marvel_rivals" | "rust"
        | "deadlock" => &["Steam", "Epic Games"],
        _ => &[
            "Steam",
            "Epic Games",
            "EA App",
            "Riot Games",
            "Ubisoft",
            "Battle.net",
        ],
    };
    for pref in preferred_launchers {
        if let Some(found) = identities
            .iter()
            .find(|id| id.launcher.eq_ignore_ascii_case(pref) && !id.display_id.trim().is_empty())
        {
            return Some(found.display_id.clone());
        }
    }
    identities
        .first()
        .map(|i| i.display_id.clone())
        .filter(|s| !s.trim().is_empty())
}

pub fn identity_matches_active_launcher_account(
    game: &str,
    record_identity: Option<&str>,
    identities: &[LocalLauncherIdentity],
) -> bool {
    let Some(rec_id) = record_identity.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let g_low = game.trim().to_ascii_lowercase();
    let candidate_launchers: &[&str] = match g_low.as_str() {
        "valorant" | "lol" | "league_of_legends" | "league of legends" => &["Riot Games"],
        "cs2" | "counter-strike 2" | "dota2" | "dota 2" => &["Steam"],
        "fortnite" | "rocket_league" | "rocket league" => &["Epic Games", "Steam"],
        "fc26" | "fc27" | "battlefield" | "ea sports fc" => &["EA App", "Steam"],
        "apex_legends" | "apex legends" => &["Steam", "EA App"],
        "rainbow_six_siege" | "rainbow six siege" | "r6" => &["Ubisoft", "Steam"],
        "overwatch2" | "overwatch 2" | "warzone" | "call_of_duty" | "cod" => {
            &["Battle.net", "Steam"]
        }
        _ => return true,
    };
    let active_for_game: Vec<&str> = identities
        .iter()
        .filter(|id| {
            candidate_launchers
                .iter()
                .any(|l| id.launcher.eq_ignore_ascii_case(l))
                && !id.display_id.trim().is_empty()
        })
        .map(|id| id.display_id.trim())
        .collect();
    if active_for_game.is_empty() {
        return true;
    }
    let rec_base = rec_id.split('#').next().unwrap_or(rec_id).trim();
    active_for_game.iter().any(|act| {
        let act_base = act.split('#').next().unwrap_or(act).trim();
        act.eq_ignore_ascii_case(rec_id) || (!rec_base.is_empty() && act_base.eq_ignore_ascii_case(rec_base))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_raw_telemetry_id_handles_roman_numerals_and_dust_ii() {
        assert_eq!(clean_raw_telemetry_id("de_dust_ii"), "Dust II");
        assert_eq!(clean_raw_telemetry_id("de_dust2"), "Dust II");
        assert_eq!(clean_raw_telemetry_id("act_iii_finale"), "Act III Finale");
        assert_eq!(clean_raw_telemetry_id("black_ops_vi"), "Black Ops VI");
        assert_eq!(clean_raw_telemetry_id("de_mirage"), "Mirage");
    }
}