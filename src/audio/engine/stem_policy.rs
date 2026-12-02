#![allow(dead_code, unused_imports)]
use bytes::Bytes;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessLoopbackError {
    UnsupportedPlatform,
    UnsupportedWindowsBuild(u32),
    InvalidTargetPid,
    ActivationFailed(String),
}

impl std::fmt::Display for ProcessLoopbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedPlatform => write!(f, "process loopback requires Windows"),
            Self::UnsupportedWindowsBuild(b) => write!(
                f,
                "Windows build {b} is below minimum build {MIN_PROCESS_LOOPBACK_WINDOWS_BUILD} for process loopback"
            ),
            Self::InvalidTargetPid => write!(f, "target process ID for process loopback must be non-zero"),
            Self::ActivationFailed(msg) => write!(f, "ActivateAudioInterfaceAsync failed: {msg}"),
        }
    }
}

impl std::error::Error for ProcessLoopbackError {}

pub fn is_process_loopback_build_supported(build_number: u32) -> bool {
    build_number >= MIN_PROCESS_LOOPBACK_WINDOWS_BUILD
}

#[derive(Clone, Debug)]
pub struct DynamicStemChunk {
    pub id: String,
    pub name: String,
    pub exe: String,
    pub icon_path: Option<String>,
    pub frames: Vec<(f32, f32)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredStemGroup {
    pub id: String,
    pub name: String,
    pub exe: String,
    pub root_pid: u32,
    pub root_pids: Vec<u32>,
    pub pids: Vec<u32>,
}

pub fn query_windows_build_number() -> u32 {
    #[cfg(windows)]
    unsafe {
        #[allow(clippy::upper_case_acronyms)]
        #[repr(C)]
        struct OSVERSIONINFOEXW {
            dw_os_version_info_size: u32,
            dw_major_version: u32,
            dw_minor_version: u32,
            dw_build_number: u32,
            dw_platform_id: u32,
            sz_csd_version: [u16; 128],
            w_service_pack_major: u16,
            w_service_pack_minor: u16,
            w_suite_mask: u16,
            w_product_type: u8,
            w_reserved: u8,
        }
        let mut vi: OSVERSIONINFOEXW = std::mem::zeroed();
        vi.dw_os_version_info_size = std::mem::size_of::<OSVERSIONINFOEXW>() as u32;
        extern "system" {
            fn RtlGetVersion(lpVersionInformation: *mut std::ffi::c_void) -> i32;
        }
        if RtlGetVersion(&mut vi as *mut _ as *mut std::ffi::c_void) == 0 {
            return vi.dw_build_number;
        }
        19041
    }
    #[cfg(not(windows))]
    0
}

pub fn probe_process_loopback_capability() -> Result<(), String> {
    #[cfg(windows)]
    {
        let build = query_windows_build_number();
        if !is_process_loopback_build_supported(build) {
            let reason = format!(
                "Windows build 19041+ required (detected build {build})"
            );
            record_stem_failure_reason(Some(reason.clone()));
            return Err(reason);
        }
        if let Some(fail) = last_stem_failure_reason() {
            return Err(fail);
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err("process loopback requires Windows".to_string())
    }
}

pub fn normalize_exe_stem_lower(exe: &str) -> String {
    let file_part = exe
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe)
        .trim()
        .to_lowercase();
    file_part
        .strip_suffix(".exe")
        .unwrap_or(&file_part)
        .trim()
        .to_string()
}

pub fn is_system_or_shell_process(exe: &str) -> bool {
    let stem = normalize_exe_stem_lower(exe);
    if stem.is_empty() {
        return false;
    }
    matches!(
        stem.as_str(),
        "system"
            | "idle"
            | "registry"
            | "smss"
            | "csrss"
            | "wininit"
            | "services"
            | "lsass"
            | "svchost"
            | "winlogon"
            | "explorer"
            | "dwm"
            | "audiodg"
            | "fontdrvhost"
            | "spoolsv"
            | "taskhostw"
            | "sihost"
            | "runtimebroker"
            | "applicationframehost"
            | "conhost"
            | "dllhost"
            | "wmiprvse"
            | "searchhost"
            | "startmenuexperiencehost"
            | "shellexperiencehost"
            | "ctfmon"
            | "smartscreen"
            | "securityhealthservice"
            | "MsMpEng"
            | "msmpeng"
    )
}

pub fn is_known_game_launcher_process(exe: &str) -> bool {
    let stem = normalize_exe_stem_lower(exe);
    matches!(
        stem.as_str(),
        "steam"
            | "steamservice"
            | "gameoverlayui"
            | "ea"
            | "eadesktop"
            | "eabackgroundservice"
            | "ealocalhostsvc"
            | "link2ea"
            | "origin"
            | "originwebhelper"
            | "originclientservice"
            | "riotclientservices"
            | "riotclientux"
            | "riotclientuxrender"
            | "riotclientcrashhandler"
            | "vgtray"
            | "vgc"
            | "epicgameslauncher"
            | "epicwebhelper"
            | "epiconlineservices"
            | "eosoverlayrenderer-win64-shipping"
            | "eosoverlayrenderer-win32-shipping"
            | "battlenet"
            | "battle.net"
            | "agent"
            | "ubisoftconnect"
            | "upc"
            | "uplay"
            | "uplaywebcore"
            | "galaxyclient"
            | "galaxyclienthelper"
            | "gogcals"
            | "xboxapp"
            | "xboxpcapp"
            | "gamingservices"
            | "gamingservicesnet"
            | "playnite.desktopapp"
            | "playnite.fullscreenapp"
            | "faceit"
            | "faceitclient"
    )
}

pub fn is_forbidden_stem_capture_root(exe: &str) -> bool {
    let stem = normalize_exe_stem_lower(exe);
    stem.is_empty()
        || is_system_or_shell_process(&stem)
        || is_known_game_launcher_process(&stem)
        || stem == "steamwebhelper"
}

pub fn is_known_priority_stem_app(id: &str, exe: &str) -> bool {
    if id.eq_ignore_ascii_case("game") || id.eq_ignore_ascii_case("discord") {
        return true;
    }
    let stem = normalize_exe_stem_lower(exe);
    matches!(
        stem.as_str(),
        "discord"
            | "discordptb"
            | "discordcanary"
            | "vesktop"
            | "teamspeak"
            | "ts3client_win64"
            | "slack"
            | "telegram"
            | "whatsapp"
            | "guilded"
            | "spotify"
            | "foobar2000"
            | "vlc"
            | "mpv"
            | "potplayer"
            | "potplayermini64"
            | "itunes"
            | "applemusic"
            | "tidal"
            | "musicbee"
            | "aimp"
            | "chrome"
            | "brave"
            | "msedge"
            | "firefox"
            | "opera"
            | "vivaldi"
            | "arc"
            | "waterfox"
            | "zen"
    )
}

pub fn is_auxiliary_isolated_stem_id(id: &str, exe: &str) -> bool {
    let low_id = id.trim().to_lowercase();
    if low_id == "game" || low_id == "mic" || low_id == "microphone" || low_id == "unseparated" {
        return false;
    }
    if low_id == "discord" || low_id == "other" {
        return true;
    }
    let stem = normalize_exe_stem_lower(exe);
    if !stem.is_empty() && crate::recorder::capture::is_known_game_executable(&format!("{stem}.exe")) {
        return false;
    }
    true
}

pub fn compute_master_clean_system_sample(
    has_isolated_stems: bool,
    dynamic_chunks: &[DynamicStemChunk],
    frame_idx: usize,
    raw_sys: (f32, f32),
    raw_comms: (f32, f32),
) -> (f32, f32) {
    let sys_l = if raw_sys.0.is_finite() { raw_sys.0 } else { 0.0 };
    let sys_r = if raw_sys.1.is_finite() { raw_sys.1 } else { 0.0 };
    let comms_l = if raw_comms.0.is_finite() { raw_comms.0 } else { 0.0 };
    let comms_r = if raw_comms.1.is_finite() { raw_comms.1 } else { 0.0 };
    let has_sys = sys_l.abs() > 1e-6 || sys_r.abs() > 1e-6;
    let has_comms = comms_l.abs() > 1e-6 || comms_r.abs() > 1e-6;
    match (has_sys, has_comms) {
        (true, true) => (
            soft_limit_sample(sys_l + comms_l),
            soft_limit_sample(sys_r + comms_r),
        ),
        (true, false) => (sys_l, sys_r),
        (false, true) => (comms_l, comms_r),
        (false, false) => {
            if has_isolated_stems && !dynamic_chunks.is_empty() {
                let mut sum_l = 0.0f32;
                let mut sum_r = 0.0f32;
                for chunk in dynamic_chunks {
                    if matches!(chunk.id.as_str(), "mic" | "microphone" | "unseparated") {
                        continue;
                    }
                    if let Some(&(l, r)) = chunk.frames.get(frame_idx) {
                        if l.is_finite() {
                            sum_l += l;
                        }
                        if r.is_finite() {
                            sum_r += r;
                        }
                    }
                }
                (soft_limit_sample(sum_l), soft_limit_sample(sum_r))
            } else {
                (0.0, 0.0)
            }
        }
    }
}

fn matches_active_game_name_or_known(exe: &str, active_game_name: Option<&str>) -> bool {
    if is_forbidden_stem_capture_root(exe) {
        return false;
    }
    let exe_low = exe.trim().to_lowercase();
    let exe_with_ext = if exe_low.ends_with(".exe") {
        exe_low.clone()
    } else {
        format!("{exe_low}.exe")
    };
    if let Some(gn) = active_game_name
        .map(str::trim)
        .filter(|gn| !gn.is_empty() && !gn.eq_ignore_ascii_case("Desktop") && !gn.eq_ignore_ascii_case("System"))
    {
        let g_clean = gn.to_lowercase().replace(' ', "");
        let e_clean = normalize_exe_stem_lower(&exe_low).replace(' ', "");
        if (!g_clean.is_empty() && e_clean.contains(&g_clean))
            || crate::recorder::capture::matches_game_executable(&exe_with_ext, &gn.to_lowercase())
        {
            return true;
        }
    }
    crate::recorder::capture::is_known_game_executable(&exe_with_ext)
}

fn resolve_game_child_from_launcher(
    launcher_pid: u32,
    sessions: &[(u32, String, f32)],
    parent_map: &std::collections::HashMap<u32, (u32, String)>,
    active_game_pid: Option<u32>,
    active_game_name: Option<&str>,
) -> Option<(u32, String)> {
    if let Some(gpid) = active_game_pid.filter(|&p| p != 0 && p != launcher_pid) {
        if let Some((_, s_exe, _)) = sessions.iter().find(|(p, _, _)| *p == gpid) {
            if !is_forbidden_stem_capture_root(s_exe) {
                return Some((gpid, s_exe.clone()));
            }
        }
        if let Some(&(p_pid, ref p_exe)) = parent_map.get(&gpid) {
            if p_pid == launcher_pid && !is_forbidden_stem_capture_root(p_exe) {
                return Some((gpid, p_exe.clone()));
            }
            if p_pid == launcher_pid {
                let fallback_exe = active_game_name
                    .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("Desktop"))
                    .map(|s| format!("{}.exe", s.to_lowercase().replace(' ', "")))
                    .unwrap_or_else(|| "game.exe".to_string());
                return Some((gpid, fallback_exe));
            }
        }
    }
    for &(s_pid, ref s_exe, _) in sessions {
        if s_pid != 0
            && s_pid != launcher_pid
            && !is_forbidden_stem_capture_root(s_exe)
            && matches_active_game_name_or_known(s_exe, active_game_name)
        {
            return Some((s_pid, s_exe.clone()));
        }
    }
    let mut candidate_children: Vec<(u32, String)> = Vec::new();
    for (&child_pid, &(p_pid, ref associated_exe)) in parent_map {
        if child_pid == 0 || child_pid == launcher_pid {
            continue;
        }
        let mut cur = child_pid;
        let mut hops = 0usize;
        let mut is_descendant = p_pid == launcher_pid;
        while !is_descendant && hops < 6 {
            let Some(&(next_p, _)) = parent_map.get(&cur) else {
                break;
            };
            if next_p == 0 || next_p == cur {
                break;
            }
            if next_p == launcher_pid {
                is_descendant = true;
                break;
            }
            cur = next_p;
            hops += 1;
        }
        if is_descendant
            && !is_forbidden_stem_capture_root(associated_exe)
            && matches_active_game_name_or_known(associated_exe, active_game_name)
        {
            candidate_children.push((child_pid, associated_exe.clone()));
        }
    }
    candidate_children.sort_by_key(|(pid, _)| *pid);
    candidate_children.into_iter().next()
}

pub fn group_process_sessions(
    sessions: &[(u32, String, f32)],
    parent_map: &std::collections::HashMap<u32, (u32, String)>,
    active_game_pid: Option<u32>,
    active_game_name: Option<&str>,
) -> Vec<DiscoveredStemGroup> {
    let mut id_to_group: std::collections::HashMap<String, (DiscoveredStemGroup, f32)> =
        std::collections::HashMap::new();

    let pid_exe_lookup: std::collections::HashMap<u32, String> = sessions
        .iter()
        .filter(|(p, e, _)| *p != 0 && !e.trim().is_empty())
        .map(|(p, e, _)| (*p, e.clone()))
        .collect();

    for &(pid, ref exe, peak) in sessions {
        if pid == 0 || exe.trim().is_empty() || is_system_or_shell_process(exe) {
            continue;
        }

        let (effective_pid, effective_exe) = if is_known_game_launcher_process(exe) {
            if let Some((resolved_pid, resolved_exe)) = resolve_game_child_from_launcher(
                pid,
                sessions,
                parent_map,
                active_game_pid,
                active_game_name,
            ) {
                if sessions.iter().any(|(sp, _, _)| *sp == resolved_pid) {
                    continue;
                }
                (resolved_pid, resolved_exe)
            } else {
                continue;
            }
        } else {
            (pid, exe.clone())
        };

        let mut root = effective_pid;
        let mut visited = std::collections::HashSet::new();
        visited.insert(effective_pid);
        let eff_stem_low = normalize_exe_stem_lower(&effective_exe);

        while let Some(&(parent_pid, ref parent_exe_raw)) = parent_map.get(&root) {
            if parent_pid == 0 || !visited.insert(parent_pid) {
                break;
            }
            let verified_parent_exe = pid_exe_lookup
                .get(&parent_pid)
                .map(|s| s.as_str())
                .unwrap_or(parent_exe_raw.as_str());
            if verified_parent_exe.trim().is_empty()
                || is_forbidden_stem_capture_root(verified_parent_exe)
                || is_forbidden_stem_capture_root(parent_exe_raw)
            {
                break;
            }
            let parent_stem_low = normalize_exe_stem_lower(verified_parent_exe);
            let same_executable =
                !eff_stem_low.is_empty() && parent_stem_low == eff_stem_low;
            if same_executable {
                root = parent_pid;
            } else {
                break;
            }
        }

        let is_game = !is_forbidden_stem_capture_root(&effective_exe)
            && (active_game_pid == Some(effective_pid)
                || active_game_pid == Some(root)
                || matches_active_game_name_or_known(&effective_exe, active_game_name));

        let is_discord = normalize_exe_stem_lower(&effective_exe).contains("discord");

        let (stem_id, stem_name) = if is_game {
            (
                "game".to_string(),
                active_game_name
                    .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("Desktop"))
                    .unwrap_or("Game")
                    .to_string(),
            )
        } else if is_discord {
            ("discord".to_string(), "Discord".to_string())
        } else {
            let stem = effective_exe
                .strip_suffix(".exe")
                .or_else(|| effective_exe.strip_suffix(".EXE"))
                .unwrap_or(&effective_exe);
            let mut cap = stem.to_string();
            if let Some(first) = cap.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            (crate::clips::metadata::sanitize_stem_id(stem), cap)
        };

        let primary_target_pid = if is_game { effective_pid } else { root };

        let entry = id_to_group.entry(stem_id.clone()).or_insert_with(|| {
            let mut initial_roots = vec![primary_target_pid];
            if root != primary_target_pid && !is_forbidden_stem_capture_root(&effective_exe) {
                initial_roots.push(root);
            }
            (
                DiscoveredStemGroup {
                    id: stem_id,
                    name: stem_name,
                    exe: effective_exe.clone(),
                    root_pid: primary_target_pid,
                    root_pids: initial_roots,
                    pids: Vec::new(),
                },
                0.0f32,
            )
        });
        if peak > entry.1 {
            entry.1 = peak;
            entry.0.root_pid = primary_target_pid;
            entry.0.exe = effective_exe.clone();
        }
        if !entry.0.root_pids.contains(&primary_target_pid) {
            entry.0.root_pids.insert(0, primary_target_pid);
        }
        if root != primary_target_pid && !entry.0.root_pids.contains(&root) {
            entry.0.root_pids.push(root);
        }
        if !entry.0.pids.contains(&effective_pid) {
            entry.0.pids.push(effective_pid);
        }
    }

    let mut list_with_peaks: Vec<(DiscoveredStemGroup, f32)> = id_to_group.into_values().collect();
    list_with_peaks.sort_by(|(a, pa), (b, pb)| {
        let rank = |id: &str| match id {
            "game" => 0,
            "discord" => 1,
            _ => 2,
        };
        rank(&a.id)
            .cmp(&rank(&b.id))
            .then_with(|| pb.partial_cmp(pa).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.name.cmp(&b.name))
    });

    if list_with_peaks.len() > MAX_DYNAMIC_APP_STEMS {
        let mut kept: Vec<DiscoveredStemGroup> = list_with_peaks
            .iter()
            .take(MAX_DYNAMIC_APP_STEMS - 1)
            .map(|(g, _)| g.clone())
            .collect();
        let mut other_roots = Vec::new();
        let mut other_pids = Vec::new();
        let mut primary_root = 0u32;
        for (overflow, _) in list_with_peaks.into_iter().skip(MAX_DYNAMIC_APP_STEMS - 1) {
            if primary_root == 0 {
                primary_root = overflow.root_pid;
            }
            for r in overflow.root_pids {
                if !other_roots.contains(&r) {
                    other_roots.push(r);
                }
            }
            for p in overflow.pids {
                if !other_pids.contains(&p) {
                    other_pids.push(p);
                }
            }
        }
        kept.push(DiscoveredStemGroup {
            id: "other".to_string(),
            name: "Other".to_string(),
            exe: "other.exe".to_string(),
            root_pid: primary_root,
            root_pids: other_roots,
            pids: other_pids,
        });
        kept
    } else {
        list_with_peaks.into_iter().map(|(g, _)| g).collect()
    }
}

