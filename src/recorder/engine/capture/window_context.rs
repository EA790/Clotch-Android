pub fn is_minecraft_java_process(
    exe_lower: &str,
    cmdline_lower: &str,
    window_title: &str,
) -> bool {
    let stem = exe_lower.trim().trim_end_matches(".exe");
    if !matches!(stem, "java" | "javaw") {
        return false;
    }
    cmdline_lower.to_ascii_lowercase().contains("minecraft")
        || window_title
            .trim()
            .to_ascii_lowercase()
            .starts_with("minecraft")
}

pub fn is_clotch_self_title(raw_title: &str) -> bool {
    let low = raw_title.trim().to_ascii_lowercase();
    low == "clotch"
        || low.starts_with("clotch ")
        || low.starts_with("clotch -")
        || low.starts_with("clotch —")
        || low.contains("clotch recorder")
}

pub fn is_known_game_executable(exe_lower: &str) -> bool {
    let stem = exe_lower.trim().trim_end_matches(".exe");
    if stem.is_empty() {
        return false;
    }
    if matches!(
        stem,
        "minecraft.windows" | "lunarclient" | "badlionclient" | "feather"
    ) {
        return true;
    }
    crate::games::definitions::all_known_game_executables()
        .into_iter()
        .any(|known| {
            let k = known.trim_end_matches(".exe");
            k.eq_ignore_ascii_case(stem)
        })
}

pub fn classify_executable_context(
    exe_lower: &str,
    fg_pid: u32,
    active_pid_filter: Option<u32>,
    active_game_name: Option<&str>,
) -> crate::recorder::engine::buffer::CaptureContext {
    use crate::recorder::engine::buffer::CaptureContext;
    if let Some(t_pid) = active_pid_filter {
        if t_pid != 0 && fg_pid == t_pid {
            return CaptureContext::Game;
        }
    }
    if let Some(g_name) = active_game_name {
        if !g_name.eq_ignore_ascii_case("desktop")
            && matches_game_executable(exe_lower, &g_name.to_lowercase())
        {
            return CaptureContext::Game;
        }
    }
    if is_known_game_executable(exe_lower) {
        return CaptureContext::Game;
    }
    let stem = exe_lower.trim_end_matches(".exe");
    if matches!(
        stem,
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
    ) {
        return CaptureContext::Social;
    }
    if matches!(
        stem,
        "chrome"
            | "msedge"
            | "firefox"
            | "brave"
            | "opera"
            | "vivaldi"
            | "vlc"
            | "mpv"
            | "potplayer"
            | "potplayermini64"
            | "spotify"
            | "netflix"
    ) {
        return CaptureContext::Media;
    }
    CaptureContext::Desktop
}

pub fn matches_game_executable(exe_lower: &str, game_lower: &str) -> bool {
    let exe_trimmed = exe_lower.trim();
    let game_trimmed = game_lower.trim();
    if exe_trimmed == "explorer.exe" || exe_trimmed.is_empty() || game_trimmed.is_empty() {
        return false;
    }
    let stem = exe_trimmed.trim_end_matches(".exe");
    let g_stem = game_trimmed.trim_end_matches(".exe");
    if stem.eq_ignore_ascii_case(g_stem) {
        return true;
    }
    let canonical = crate::games::definitions::canonical_game_key(g_stem);
    if stem.eq_ignore_ascii_case(&canonical) {
        return true;
    }
    if canonical == "minecraft"
        && matches!(
            stem,
            "minecraft.windows"
                | "javaw"
                | "java"
                | "lunarclient"
                | "badlionclient"
                | "feather"
        )
    {
        return true;
    }
    if let Some(desc) = crate::games::definitions::descriptor_for_game(&canonical) {
        for &exe in desc.executables {
            let e_stem = exe.trim_end_matches(".exe");
            if e_stem.eq_ignore_ascii_case(stem) || exe.eq_ignore_ascii_case(exe_trimmed) {
                return true;
            }
        }
    }
    false
}


// Windows window enumeration removed: Windows is built from a separate tree.
// The unix path below is the only implementation here.

#[cfg(not(windows))]
mod unix_impl {
    use super::matches_game_executable;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum EncoderBackendKind {
        NvencD3d11,
        AmfMft,
        QuickSyncMft,
        SoftwareMft,
        LinuxVaapi,
        LinuxNvenc,
        LinuxSoftwareX264,
    }

    pub fn query_qpc() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(1)
    }

    pub fn query_qpc_freq() -> i64 {
        1_000_000_000
    }

    pub fn detect_foreground_context(
        active_pid_filter: Option<u32>,
        active_game_name: Option<&str>,
    ) -> crate::recorder::engine::buffer::CaptureContext {
        if let Some(pid) = active_pid_filter.filter(|&p| p != 0) {
            if is_target_process_focused(Some(pid)) {
                return crate::recorder::engine::buffer::CaptureContext::Game;
            }
            return crate::recorder::engine::buffer::CaptureContext::Desktop;
        }
        if active_game_name.is_some_and(|g| !g.trim().is_empty() && !g.eq_ignore_ascii_case("desktop")) {
            if find_target_window(active_game_name).is_some() {
                return crate::recorder::engine::buffer::CaptureContext::Game;
            }
        }
        crate::recorder::engine::buffer::CaptureContext::Desktop
    }

    pub fn is_target_process_focused(target_pid: Option<u32>) -> bool {
        let Some(pid) = target_pid else {
            return true;
        };
        if pid == 0 {
            return true;
        }
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }

    pub fn find_window_by_pid(target_pid: u32) -> Option<usize> {
        if target_pid != 0 && std::path::Path::new(&format!("/proc/{target_pid}")).exists() {
            Some(target_pid as usize)
        } else {
            None
        }
    }

    pub fn find_target_window(game_name: Option<&str>) -> Option<(usize, u32)> {
        let target = game_name?;
        let entries = std::fs::read_dir("/proc").ok()?;
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Ok(pid) = fname.to_string_lossy().parse::<u32>() else {
                continue;
            };
            if let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) {
                let c_low = comm.trim().to_lowercase();
                if matches_game_executable(&c_low, &target.to_lowercase()) {
                    return Some((pid as usize, pid));
                }
            }
        }
        None
    }
}

#[cfg(not(windows))]
pub use unix_impl::*;

#[cfg(test)]
mod context_tests {
    use super::classify_executable_context;
    use crate::recorder::engine::buffer::CaptureContext;

    #[test]
    fn foreground_exe_classification_never_forces_game_on_discord_media_or_desktop() {
        let active_pid = Some(4242);
        let active_game = Some("valorant");

        assert_eq!(
            classify_executable_context("valorant-win64-shipping.exe", 4242, active_pid, active_game),
            CaptureContext::Game
        );
        assert_eq!(
            classify_executable_context("discord.exe", 1111, active_pid, active_game),
            CaptureContext::Social
        );
        assert_eq!(
            classify_executable_context("msedge.exe", 2222, active_pid, active_game),
            CaptureContext::Media
        );
        assert_eq!(
            classify_executable_context("explorer.exe", 3333, active_pid, active_game),
            CaptureContext::Desktop
        );
    }
}
