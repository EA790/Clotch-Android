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

#[cfg(windows)]
mod win_ctx {
    use super::matches_game_executable;
    use crate::recorder::engine::buffer::CaptureContext;
    use std::ffi::c_void;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, RECT};
    use windows::Win32::System::Performance::{
        QueryPerformanceCounter, QueryPerformanceFrequency,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClientRect, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
        IsWindow, IsWindowVisible,
    };

    static LAST_CHECKED_HWND: AtomicUsize = AtomicUsize::new(0);
    static LAST_CHECKED_PID: AtomicU32 = AtomicU32::new(0);
    static LAST_CHECKED_FOCUSED: AtomicBool = AtomicBool::new(true);
    static LAST_CTX_HWND: AtomicUsize = AtomicUsize::new(0);
    static LAST_CTX_TARGET_PID: AtomicU32 = AtomicU32::new(0);
    static LAST_CTX_GAME_HASH: AtomicU64 = AtomicU64::new(0);
    static LAST_CTX_VAL: AtomicUsize = AtomicUsize::new(0);

    fn query_process_exe_name_lower(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        unsafe {
            if let Ok(proc_handle) =
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            {
                let mut exe_buf = [0u16; 512];
                let mut len = exe_buf.len() as u32;
                let ok = QueryFullProcessImageNameW(
                    proc_handle,
                    PROCESS_NAME_FORMAT(0),
                    windows::core::PWSTR(exe_buf.as_mut_ptr()),
                    &mut len,
                )
                .is_ok();
                let _ = CloseHandle(proc_handle);
                if ok && len > 0 {
                    let path_str = String::from_utf16_lossy(&exe_buf[..len as usize]);
                    if let Some(fname) = Path::new(&path_str)
                        .file_name()
                        .and_then(|n| n.to_str())
                    {
                        return Some(fname.to_lowercase());
                    }
                }
            }

            #[repr(C)]
            struct ProcessEntry32W {
                dw_size: u32,
                cnt_usage: u32,
                th32_process_id: u32,
                th32_default_heap_id: usize,
                th32_module_id: u32,
                cnt_threads: u32,
                th32_parent_process_id: u32,
                pc_pri_class_base: i32,
                dw_flags: u32,
                sz_exe_file: [u16; 260],
            }
            #[link(name = "kernel32")]
            extern "system" {
                fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> isize;
                fn Process32FirstW(h_snapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
                fn Process32NextW(h_snapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
            }
            const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap != 0 && snap != -1 {
                let mut pe = std::mem::zeroed::<ProcessEntry32W>();
                pe.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
                let mut found_name: Option<String> = None;
                if Process32FirstW(snap, &mut pe) != 0 {
                    loop {
                        if pe.th32_process_id == pid {
                            let nul = pe
                                .sz_exe_file
                                .iter()
                                .position(|&c| c == 0)
                                .unwrap_or(pe.sz_exe_file.len());
                            if nul > 0 {
                                let s = String::from_utf16_lossy(&pe.sz_exe_file[..nul]);
                                found_name = Some(s.to_lowercase());
                            }
                            break;
                        }
                        if Process32NextW(snap, &mut pe) == 0 {
                            break;
                        }
                    }
                }
                let _ = CloseHandle(windows::Win32::Foundation::HANDLE(snap as *mut c_void));
                if found_name.is_some() {
                    return found_name;
                }
            }
        }
        None
    }

    pub fn query_qpc() -> i64 {
        let mut count = 0i64;
        unsafe {
            let _ = QueryPerformanceCounter(&mut count);
        }
        count
    }

    pub fn query_qpc_freq() -> i64 {
        let mut freq = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut freq);
        }
        freq.max(1)
    }

    pub fn is_valid_game_window(hwnd: HWND) -> bool {
        if hwnd.0.is_null() {
            return false;
        }
        unsafe {
            if !IsWindow(hwnd).as_bool()
                || !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
            {
                return false;
            }
            let mut rect = RECT::default();
            GetClientRect(hwnd, &mut rect).is_ok()
                && (rect.right - rect.left) >= 320
                && (rect.bottom - rect.top) >= 200
        }
    }

    pub fn detect_foreground_context(
        active_pid_filter: Option<u32>,
        active_game_name: Option<&str>,
    ) -> CaptureContext {
        use super::classify_executable_context;
        let game_hash: u64 = active_game_name
            .map(|g| {
                let mut h = 14695981039346656037u64;
                for b in g.bytes() {
                    h ^= b.to_ascii_lowercase() as u64;
                    h = h.wrapping_mul(1099511628211u64);
                }
                h
            })
            .unwrap_or(0);
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                LAST_CTX_HWND.store(0, Ordering::Relaxed);
                LAST_CTX_VAL.store(CaptureContext::Desktop as usize, Ordering::Relaxed);
                return CaptureContext::Desktop;
            }
            static LAST_CTX_TS_MS: AtomicU64 = AtomicU64::new(0);
            let now_check_ms = crate::recorder::now_ms();
            let raw_hwnd = hwnd.0 as usize;
            let t_pid = active_pid_filter.unwrap_or(0);
            let cached_val = LAST_CTX_VAL.load(Ordering::Relaxed);
            let last_ts = LAST_CTX_TS_MS.load(Ordering::Relaxed);
            if raw_hwnd == LAST_CTX_HWND.load(Ordering::Relaxed)
                && t_pid == LAST_CTX_TARGET_PID.load(Ordering::Relaxed)
                && game_hash == LAST_CTX_GAME_HASH.load(Ordering::Relaxed)
                && (cached_val != (CaptureContext::Desktop as usize)
                    || now_check_ms.saturating_sub(last_ts) < 1000)
            {
                return CaptureContext::from_usize(cached_val);
            }
            LAST_CTX_TS_MS.store(now_check_ms, Ordering::Relaxed);
            let mut fg_pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut fg_pid));
            let exe_lower = query_process_exe_name_lower(fg_pid).unwrap_or_default();
            let ctx = classify_executable_context(
                &exe_lower,
                fg_pid,
                active_pid_filter,
                active_game_name,
            );
            LAST_CTX_HWND.store(raw_hwnd, Ordering::Relaxed);
            LAST_CTX_TARGET_PID.store(t_pid, Ordering::Relaxed);
            LAST_CTX_GAME_HASH.store(game_hash, Ordering::Relaxed);
            LAST_CTX_VAL.store(ctx as usize, Ordering::Relaxed);
            ctx
        }
    }

    pub fn is_target_process_focused(target_pid: Option<u32>) -> bool {
        let Some(t_pid) = target_pid else {
            return true;
        };
        if t_pid == 0 {
            return true;
        }
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return false;
            }
            let raw_hwnd = hwnd.0 as usize;
            if raw_hwnd == LAST_CHECKED_HWND.load(Ordering::Relaxed)
                && t_pid == LAST_CHECKED_PID.load(Ordering::Relaxed)
            {
                return LAST_CHECKED_FOCUSED.load(Ordering::Relaxed);
            }
            let mut fg_pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut fg_pid));
            let matched = fg_pid == t_pid;
            LAST_CHECKED_HWND.store(raw_hwnd, Ordering::Relaxed);
            LAST_CHECKED_PID.store(t_pid, Ordering::Relaxed);
            LAST_CHECKED_FOCUSED.store(matched, Ordering::Relaxed);
            matched
        }
    }

    pub fn find_window_by_pid(target_pid: u32) -> Option<HWND> {
        struct SearchState {
            target_pid: u32,
            best_hwnd: Option<HWND>,
            best_area: i32,
        }

        unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let state = unsafe { &mut *(lparam.0 as *mut SearchState) };
            let mut proc_id = 0u32;
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut proc_id));
            }
            if proc_id == state.target_pid {
                unsafe {
                    let ex_style = windows::Win32::UI::WindowsAndMessaging::GetWindowLongW(
                        hwnd,
                        windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE,
                    ) as u32;
                    let is_tool = (ex_style & 0x0000_0080) != 0;
                    if !is_tool && IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() {
                        let mut rect = RECT::default();
                        if GetClientRect(hwnd, &mut rect).is_ok() {
                            let width = rect.right - rect.left;
                            let height = rect.bottom - rect.top;
                            if width >= 320 && height >= 200 {
                                let area = width * height;
                                if area > state.best_area {
                                    state.best_area = area;
                                    state.best_hwnd = Some(hwnd);
                                }
                            }
                        }
                    }
                }
            }
            BOOL(1)
        }

        let mut state = SearchState {
            target_pid,
            best_hwnd: None,
            best_area: 0,
        };

        unsafe {
            let _ = EnumWindows(Some(enum_proc), LPARAM(&mut state as *mut _ as isize));
        }

        state.best_hwnd
    }

    pub fn find_target_window(game_name: Option<&str>) -> Option<(HWND, u32)> {
        let target = game_name?;
        let target_lower = target.to_lowercase();
        if target_lower.is_empty() || target_lower == "desktop" {
            return None;
        }

        struct NameSearchState {
            target_lower: String,
            found: Option<(HWND, u32)>,
            best_score: i64,
        }

        unsafe extern "system" fn enum_by_name(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let state = unsafe { &mut *(lparam.0 as *mut NameSearchState) };
            unsafe {
                if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                    return BOOL(1);
                }
                let mut rect = RECT::default();
                if GetClientRect(hwnd, &mut rect).is_err() {
                    return BOOL(1);
                }
                let w = rect.right - rect.left;
                let h = rect.bottom - rect.top;
                if w < 640 || h < 480 {
                    return BOOL(1);
                }

                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if let Some(f_lower) = query_process_exe_name_lower(pid) {
                    if matches_game_executable(&f_lower, &state.target_lower) {
                        let launcher_penalty = if crate::games::definitions::is_launcher_or_helper_executable(&f_lower) {
                            -50_000_000i64
                        } else {
                            0i64
                        };
                        let shipping_bonus = if crate::games::definitions::is_shipping_game_executable(&f_lower) {
                            10_000_000i64
                        } else {
                            0i64
                        };
                        let score = (w as i64) * (h as i64) + shipping_bonus + launcher_penalty;
                        if state.found.is_none() || score > state.best_score {
                            state.best_score = score;
                            state.found = Some((hwnd, pid));
                        }
                    }
                }
            }
            BOOL(1)
        }

        let mut state = NameSearchState {
            target_lower,
            found: None,
            best_score: i64::MIN,
        };

        unsafe {
            let _ = EnumWindows(Some(enum_by_name), LPARAM(&mut state as *mut _ as isize));
        }

        state.found
    }
}
#[cfg(windows)]
pub use win_ctx::*;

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
