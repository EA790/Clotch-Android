use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
const SW_SHOWNORMAL: i32 = 1;

pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\unc\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

fn is_absolute_path(path: &Path) -> bool {
    if path.is_absolute() {
        return true;
    }
    let raw = path.to_string_lossy();
    let bytes = raw.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    raw.starts_with(r"\\")
}

pub fn resolve_relative_against_root(path: &Path, clips_root: &Path) -> PathBuf {
    if path.as_os_str().is_empty() {
        return strip_verbatim_prefix(clips_root);
    }
    if is_absolute_path(path) {
        return strip_verbatim_prefix(path);
    }
    strip_verbatim_prefix(&clips_root.join(path))
}

pub fn sanitize_game_folder_component(name: &str) -> Option<String> {
    let raw = name.trim();
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    if raw.contains("..") || raw.contains('/') || raw.contains('\\') {
        return None;
    }
    for component in Path::new(raw).components() {
        if !matches!(component, Component::Normal(_)) {
            return None;
        }
    }
    let forbidden = [
        '<', '>', ':', '"', '/', '\\', '|', '?', '*', ',', ';', '=', '[', ']', '@', '#', '!', '$',
        '%', '^', '&', '(', ')', '+', '~', '`',
    ];
    let mut out = String::with_capacity(raw.len().min(40));
    let mut prev_underscore = false;
    for c in raw.chars() {
        if forbidden.contains(&c) || c.is_control() {
            continue;
        }
        if c.is_whitespace() || c == '-' || c == '.' || c == '_' {
            if !out.is_empty() && !prev_underscore {
                out.push('_');
                prev_underscore = true;
            }
        } else if c.is_alphanumeric() {
            out.push(c);
            prev_underscore = false;
        }
        if out.chars().count() >= 36 {
            break;
        }
    }
    let trimmed = out.trim_matches(|c: char| c == '_' || c == '.' || c.is_whitespace());
    if trimmed.is_empty() {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return Some(format!("Game_{trimmed}"));
    }
    Some(trimmed.to_string())
}

pub fn resolve_existing_game_dir(clips_root: &Path, game_name: &str) -> Option<PathBuf> {
    let component = sanitize_game_folder_component(game_name)?;
    let mut comps = Path::new(&component).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => {}
        _ => return None,
    }
    let candidate = clips_root.join(&component);
    if candidate.is_dir() {
        Some(strip_verbatim_prefix(&candidate))
    } else {
        None
    }
}

pub fn resolve_existing_target_or_ancestor(path: &Path, clips_root: &Path) -> (PathBuf, bool) {
    let candidate = resolve_relative_against_root(path, clips_root);
    if candidate.exists() {
        let is_file = candidate.is_file();
        let normalized = candidate
            .canonicalize()
            .map(|p| strip_verbatim_prefix(&p))
            .unwrap_or(candidate);
        return (normalized, is_file);
    }
    for ancestor in candidate.ancestors().skip(1) {
        if !ancestor.as_os_str().is_empty() && ancestor.is_dir() {
            let normalized = ancestor
                .canonicalize()
                .map(|p| strip_verbatim_prefix(&p))
                .unwrap_or_else(|_| strip_verbatim_prefix(ancestor));
            return (normalized, false);
        }
    }
    let _ = std::fs::create_dir_all(clips_root);
    let normalized = clips_root
        .canonicalize()
        .map(|p| strip_verbatim_prefix(&p))
        .unwrap_or_else(|_| strip_verbatim_prefix(clips_root));
    (normalized, false)
}

fn is_windows_drive_root(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
}

pub fn build_explorer_raw_arg(path: &Path, is_file: bool) -> OsString {
    let cleaned = strip_verbatim_prefix(path);
    let raw = cleaned.to_string_lossy();
    let stripped_quotes = raw.replace('"', "");
    let trimmed = if stripped_quotes.len() > 1 && !is_windows_drive_root(&stripped_quotes) {
        stripped_quotes.trim_end_matches('\\')
    } else {
        stripped_quotes.as_str()
    };
    let trailing_backslashes = trimmed.chars().rev().take_while(|&c| c == '\\').count();
    let mut escaped = String::with_capacity(trimmed.len() + trailing_backslashes);
    escaped.push_str(trimmed);
    for _ in 0..trailing_backslashes {
        escaped.push('\\');
    }
    if is_file {
        OsString::from(format!("/select,\"{escaped}\""))
    } else {
        OsString::from(format!("\"{escaped}\""))
    }
}

#[cfg(windows)]
fn known_folder_path(folder_id: &Guid) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;

    #[link(name = "shell32")]
    extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            dw_flags: u32,
            h_token: isize,
            ppsz_path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(pv: *const std::ffi::c_void);
    }

    let mut raw_ptr: *mut u16 = std::ptr::null_mut();
    let hr = unsafe { SHGetKnownFolderPath(std::ptr::from_ref(folder_id), 0, 0, &mut raw_ptr) };
    if hr != 0 || raw_ptr.is_null() {
        return None;
    }
    let path = unsafe {
        let mut len = 0usize;
        while *raw_ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(raw_ptr, len);
        let os = OsString::from_wide(slice);
        CoTaskMemFree(raw_ptr.cast::<std::ffi::c_void>());
        PathBuf::from(os)
    };
    if path.as_os_str().is_empty() {
        None
    } else {
        Some(path)
    }
}

#[cfg(windows)]
#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[cfg(windows)]
const FOLDERID_VIDEOS: Guid = Guid {
    data1: 0x1898_9B1D,
    data2: 0x99B5,
    data3: 0x455B,
    data4: [0x84, 0x1C, 0xAB, 0x7C, 0x74, 0xE4, 0xDD, 0xFC],
};

#[cfg(windows)]
const FOLDERID_DOCUMENTS: Guid = Guid {
    data1: 0xFDD3_9AD0,
    data2: 0x238F,
    data3: 0x46AF,
    data4: [0xAD, 0xB4, 0x6C, 0x85, 0x48, 0x03, 0x69, 0xC7],
};

/// Where recordings are stored when the user has not chosen a folder.
///
/// Android gives every app a private files directory that survives reboots and
/// is removed only when the app is uninstalled. That is the right home for
/// clips; the cache directory, which `user_videos_dir` could otherwise resolve
/// to, is deleted by the system when storage runs low.
#[cfg(target_os = "android")]
pub fn default_clips_parent_dir() -> Option<PathBuf> {
    crate::platform::android::bridge::files_dir()
}

/// Desktop falls back to the user's Videos folder.
#[cfg(not(target_os = "android"))]
pub fn default_clips_parent_dir() -> Option<PathBuf> {
    user_videos_dir()
}

pub fn user_videos_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(p) = known_folder_path(&FOLDERID_VIDEOS) {
            return Some(p);
        }
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(|v| PathBuf::from(v).join("Videos"))
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_VIDEOS_DIR").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(xdg));
        }
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|v| PathBuf::from(v).join("Videos"))
    }
}

pub fn user_documents_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(p) = known_folder_path(&FOLDERID_DOCUMENTS) {
            return Some(p);
        }
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(|v| PathBuf::from(v).join("Documents"))
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DOCUMENTS_DIR").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(xdg));
        }
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|v| PathBuf::from(v).join("Documents"))
    }
}

pub fn current_exe_parent_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

pub fn resolve_clips_root_with_candidates(
    configured: Option<&Path>,
    videos_dir: Option<&Path>,
    documents_dir: Option<&Path>,
    exe_parent: Option<&Path>,
) -> Result<PathBuf, String> {
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(4);
    if let Some(cfg_path) = configured {
        if is_absolute_path(cfg_path) {
            candidates.push(cfg_path.to_path_buf());
        }
    }
    if let Some(v) = videos_dir {
        if is_absolute_path(v) {
            candidates.push(v.join("ClotchClips"));
        }
    }
    if let Some(d) = documents_dir {
        if is_absolute_path(d) {
            candidates.push(d.join("ClotchClips"));
        }
    }
    if let Some(e) = exe_parent {
        if is_absolute_path(e) {
            candidates.push(e.join("ClotchClips"));
        }
    }

    for candidate in candidates {
        if std::fs::create_dir_all(&candidate).is_ok() {
            let resolved = candidate
                .canonicalize()
                .map(|p| strip_verbatim_prefix(&p))
                .unwrap_or_else(|_| strip_verbatim_prefix(&candidate));
            return Ok(resolved);
        }
    }

    let msg = "failed to resolve or create an absolute ClotchClips root directory".to_string();
    crate::recorder::diag::log_line("SHELL_ERR", &msg);
    Err(msg)
}

pub fn resolve_default_clips_root() -> Result<PathBuf, String> {
    let videos = user_videos_dir();
    let documents = user_documents_dir();
    let exe_parent = current_exe_parent_dir();
    resolve_clips_root_with_candidates(
        None,
        videos.as_deref(),
        documents.as_deref(),
        exe_parent.as_deref(),
    )
}

#[cfg(windows)]
fn shell_execute_open(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: isize,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }

    let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    let target: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let result = unsafe {
        ShellExecuteW(
            0,
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result > 32 {
        Ok(())
    } else {
        let msg = format!(
            "ShellExecuteW failed with code {result} for path={}",
            path.display()
        );
        crate::recorder::diag::log_line("SHELL_ERR", &msg);
        Err(msg)
    }
}

pub fn open_path_in_explorer_with_root(path: &Path, clips_root: &Path) -> Result<(), String> {
    let (target, is_file) = resolve_existing_target_or_ancestor(path, clips_root);
    let raw_arg = build_explorer_raw_arg(&target, is_file);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        match std::process::Command::new("explorer.exe")
            .raw_arg(&raw_arg)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            Ok(_child) => Ok(()),
            Err(spawn_err) => {
                crate::recorder::diag::log_line(
                    "SHELL_WARN",
                    &format!(
                        "explorer.exe spawn failed ({spawn_err}) for path={}; trying ShellExecuteW",
                        target.display()
                    ),
                );
                let fallback_dir = if is_file {
                    target.parent().unwrap_or(target.as_path())
                } else {
                    target.as_path()
                };
                shell_execute_open(fallback_dir)
            }
        }
    }

    #[cfg(not(windows))]
    {
        let _ = (target, is_file, raw_arg);
        Ok(())
    }
}

pub fn open_path_in_explorer(path: &Path) -> Result<(), String> {
    let clips_root = resolve_default_clips_root()?;
    open_path_in_explorer_with_root(path, &clips_root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "clotch_shell_test_{}_{}_{}",
            name,
            std::process::id(),
            nanos
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn strip_verbatim_prefix_local_and_unc() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\G:\ClotchClips\Valorant")),
            PathBuf::from(r"G:\ClotchClips\Valorant")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\fileserver\clips\Valorant")),
            PathBuf::from(r"\\fileserver\clips\Valorant")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\unc\NAS\Share\Clip.mp4")),
            PathBuf::from(r"\\NAS\Share\Clip.mp4")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"C:\Users\User\Videos\ClotchClips")),
            PathBuf::from(r"C:\Users\User\Videos\ClotchClips")
        );
    }

    #[test]
    fn relative_path_resolves_against_clips_root() {
        let root = Path::new(r"G:\ClotchClips");
        assert_eq!(
            resolve_relative_against_root(Path::new("Valorant"), root),
            PathBuf::from(r"G:\ClotchClips").join("Valorant")
        );
        assert_eq!(
            resolve_relative_against_root(Path::new(""), root),
            PathBuf::from(r"G:\ClotchClips")
        );
        assert_eq!(
            resolve_relative_against_root(Path::new(r"D:\Other\clip.mp4"), root),
            PathBuf::from(r"D:\Other\clip.mp4")
        );
    }

    #[test]
    fn nonexistent_path_walks_up_to_nearest_ancestor_or_creates_root() {
        let tmp = unique_temp_dir("ancestor_fallback");
        let root = tmp.join("ClotchClips");
        let game_dir = root.join("Valorant");
        std::fs::create_dir_all(&game_dir).unwrap();

        let missing_clip = game_dir.join("missing_sub").join("ghost.mp4");
        let (resolved, is_file) = resolve_existing_target_or_ancestor(&missing_clip, &root);
        let expected_game = strip_verbatim_prefix(&game_dir.canonicalize().unwrap());
        assert_eq!(resolved, expected_game);
        assert!(!is_file);

        let existing_file = game_dir.join("real_clip.mp4");
        std::fs::write(&existing_file, b"mp4").unwrap();
        let (resolved_file, is_file_flag) =
            resolve_existing_target_or_ancestor(&existing_file, &root);
        let expected_file = strip_verbatim_prefix(&existing_file.canonicalize().unwrap());
        assert_eq!(resolved_file, expected_file);
        assert!(is_file_flag);

        let uncreated_root = tmp.join("BrandNewRoot").join("ClotchClips");
        let _ = std::fs::remove_dir_all(&uncreated_root);
        let completely_missing = PathBuf::from(if cfg!(windows) {
            r"Z:\NonExistentDriveForClotchTest\Nope\clip.mp4"
        } else {
            "/nonexistent_clotch_root_xyz/nope/clip.mp4"
        });
        let (fallback_resolved, fallback_is_file) =
            resolve_existing_target_or_ancestor(&completely_missing, &uncreated_root);
        assert!(!fallback_is_file);
        assert!(fallback_resolved.is_dir());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn game_folder_sanitization_and_traversal_rejection() {
        assert_eq!(
            sanitize_game_folder_component("Valorant"),
            Some("Valorant".to_string())
        );
        assert_eq!(
            sanitize_game_folder_component("Counter-Strike 2"),
            Some("Counter_Strike_2".to_string())
        );
        assert_eq!(
            sanitize_game_folder_component("Tom Clancy's: Siege?"),
            Some("Tom_Clancys_Siege".to_string())
        );
        assert_eq!(
            sanitize_game_folder_component("CON"),
            Some("Game_CON".to_string())
        );
        assert_eq!(sanitize_game_folder_component(".."), None);
        assert_eq!(sanitize_game_folder_component("../Windows"), None);
        assert_eq!(sanitize_game_folder_component(r"..\System32"), None);
        assert_eq!(sanitize_game_folder_component("Valorant/../Secret"), None);
        assert_eq!(sanitize_game_folder_component(r"Valorant\Sub"), None);
        assert_eq!(sanitize_game_folder_component("Valorant/Sub"), None);
        assert_eq!(sanitize_game_folder_component("   "), None);
    }

    #[test]
    fn resolve_existing_game_dir_only_returns_existing_safe_subdir() {
        let tmp = unique_temp_dir("game_subdir");
        let root = tmp.join("ClotchClips");
        let val_dir = root.join("Valorant");
        std::fs::create_dir_all(&val_dir).unwrap();

        assert_eq!(
            resolve_existing_game_dir(&root, "Valorant"),
            Some(strip_verbatim_prefix(&val_dir))
        );
        assert_eq!(resolve_existing_game_dir(&root, "NonExistentGame"), None);
        assert_eq!(resolve_existing_game_dir(&root, ".."), None);
        assert_eq!(resolve_existing_game_dir(&root, "../ClotchClips"), None);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clips_root_candidate_priority_order() {
        let tmp = unique_temp_dir("root_priority");
        let configured = tmp.join("CustomClips");
        let videos = tmp.join("Videos");
        let docs = tmp.join("Documents");
        let exe_dir = tmp.join("ExeDir");

        let chosen = resolve_clips_root_with_candidates(
            Some(&configured),
            Some(&videos),
            Some(&docs),
            Some(&exe_dir),
        )
        .unwrap();
        assert_eq!(chosen, strip_verbatim_prefix(&configured.canonicalize().unwrap()));

        let chosen_videos = resolve_clips_root_with_candidates(
            Some(Path::new("relative_should_skip")),
            Some(&videos),
            Some(&docs),
            Some(&exe_dir),
        )
        .unwrap();
        assert_eq!(
            chosen_videos,
            strip_verbatim_prefix(&videos.join("ClotchClips").canonicalize().unwrap())
        );

        let chosen_docs = resolve_clips_root_with_candidates(
            None,
            None,
            Some(&docs),
            Some(&exe_dir),
        )
        .unwrap();
        assert_eq!(
            chosen_docs,
            strip_verbatim_prefix(&docs.join("ClotchClips").canonicalize().unwrap())
        );

        let chosen_exe = resolve_clips_root_with_candidates(
            None,
            None,
            None,
            Some(&exe_dir),
        )
        .unwrap();
        assert_eq!(
            chosen_exe,
            strip_verbatim_prefix(&exe_dir.join("ClotchClips").canonicalize().unwrap())
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn explorer_raw_arg_builder_special_characters() {
        let file_spaces = Path::new(r"C:\Users\Test User\Videos\ClotchClips\My Ace Clip.mp4");
        assert_eq!(
            build_explorer_raw_arg(file_spaces, true),
            OsString::from(r#"/select,"C:\Users\Test User\Videos\ClotchClips\My Ace Clip.mp4""#)
        );

        let file_comma = Path::new(r"G:\ClotchClips\Valorant\Ace, 1v5, Clutch.mp4");
        assert_eq!(
            build_explorer_raw_arg(file_comma, true),
            OsString::from(r#"/select,"G:\ClotchClips\Valorant\Ace, 1v5, Clutch.mp4""#)
        );

        let file_amp = Path::new(r"G:\ClotchClips\CS2\A & B Site Hold.mp4");
        assert_eq!(
            build_explorer_raw_arg(file_amp, true),
            OsString::from(r#"/select,"G:\ClotchClips\CS2\A & B Site Hold.mp4""#)
        );

        let dir_unicode = Path::new(r"D:\مقاطع الألعاب\ClotchClips\Valorant");
        assert_eq!(
            build_explorer_raw_arg(dir_unicode, false),
            OsString::from(r#""D:\مقاطع الألعاب\ClotchClips\Valorant""#)
        );

        let dir_verbatim = Path::new(r"\\?\D:\مقاطع الألعاب\ClotchClips\");
        assert_eq!(
            build_explorer_raw_arg(dir_verbatim, false),
            OsString::from(r#""D:\مقاطع الألعاب\ClotchClips""#)
        );

        let drive_root = Path::new(r"G:\");
        assert_eq!(
            build_explorer_raw_arg(drive_root, false),
            OsString::from(r#""G:\\""#)
        );
    }
}
