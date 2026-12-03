use super::config::{StorageConfig, StorageMode};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sysinfo::Disks;

static STICKY_DRIVE_CACHE: Mutex<Option<PathBuf>> = Mutex::new(None);
static DISK_SPACE_CHECK_CACHE: OnceLock<Mutex<HashMap<(PathBuf, u64), (Instant, bool, u64)>>> =
    OnceLock::new();
static LAST_STORAGE_WARN_EPOCH_SECS: AtomicU64 = AtomicU64::new(0);

pub struct StorageManager;

struct DiskCandidate {
    mount: PathBuf,
    available_bytes: u64,
    is_removable: bool,
    fs_lower: String,
}

fn rank_auto_root_candidates(
    candidates: &[DiskCandidate],
    min_bytes: u64,
    home_dir: Option<&Path>,
    system_drive: Option<&str>,
    is_windows: bool,
) -> Vec<PathBuf> {
    let mut existing: Vec<(PathBuf, u64)> = Vec::new();
    let mut non_sys: Vec<(PathBuf, u64)> = Vec::new();
    let mut sys: Vec<(PathBuf, u64)> = Vec::new();

    for d in candidates {
        if d.is_removable || d.available_bytes < min_bytes {
            continue;
        }
        if !is_windows {
            if matches!(
                d.fs_lower.as_str(),
                "tmpfs" | "ramfs" | "devtmpfs" | "squashfs" | "overlay" | "iso9660"
            ) {
                continue;
            }
            let m_str = d.mount.to_string_lossy();
            if m_str == "/dev"
                || m_str.starts_with("/dev/")
                || m_str == "/run"
                || m_str.starts_with("/run/")
                || m_str == "/sys"
                || m_str.starts_with("/sys/")
                || m_str == "/proc"
                || m_str.starts_with("/proc/")
                || m_str == "/snap"
                || m_str.starts_with("/snap/")
                || m_str == "/boot"
                || m_str.starts_with("/boot/")
            {
                continue;
            }
        }

        let (root, is_sys) = if is_windows {
            let sys_drv = system_drive.unwrap_or("C:").to_ascii_uppercase();
            let is_s = d
                .mount
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with(&sys_drv);
            (d.mount.clone(), is_s)
        } else if d.mount == Path::new("/") {
            let Some(h) = home_dir else {
                continue;
            };
            (h.to_path_buf(), true)
        } else {
            (d.mount.clone(), false)
        };

        let clips_dir = root.join("ClotchClips");
        if clips_dir.is_dir() {
            existing.push((root, d.available_bytes));
        } else if is_sys {
            sys.push((root, d.available_bytes));
        } else {
            non_sys.push((root, d.available_bytes));
        }
    }

    existing.sort_by(|a, b| b.1.cmp(&a.1));
    non_sys.sort_by(|a, b| b.1.cmp(&a.1));
    sys.sort_by(|a, b| b.1.cmp(&a.1));

    let mut ranked = Vec::new();
    for (p, _) in existing.into_iter().chain(non_sys).chain(sys) {
        if !ranked.contains(&p) {
            ranked.push(p);
        }
    }
    ranked
}

fn normalize_for_compare(p: &Path, is_windows: bool) -> String {
    let s = p.to_string_lossy();
    let s = s
        .strip_prefix(r"\\?\")
        .or_else(|| s.strip_prefix(r"\?"))
        .unwrap_or(&s);
    let trimmed = if s.len() > 1 {
        s.trim_end_matches(['\\', '/'])
    } else {
        s
    };
    if is_windows {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_string()
    }
}

fn path_matches_mount(dir_norm: &str, mount_norm: &str) -> bool {
    if mount_norm.is_empty() {
        return false;
    }
    if mount_norm == "/" {
        return dir_norm.starts_with('/');
    }
    if dir_norm == mount_norm {
        return true;
    }
    let rest = match dir_norm.strip_prefix(mount_norm) {
        Some(r) => r,
        None => return false,
    };
    rest.starts_with('\\') || rest.starts_with('/')
}

fn pick_longest_mount_prefix_with_os(
    dir_clean: &Path,
    dir_canonical: &Path,
    mounts: &[(PathBuf, u64)],
    is_windows: bool,
) -> Option<(PathBuf, u64)> {
    let dir_norm = normalize_for_compare(dir_clean, is_windows);
    let canon_norm = normalize_for_compare(dir_canonical, is_windows);
    let mut best: Option<(PathBuf, u64, usize)> = None;
    for (mount, avail) in mounts {
        let m_norm = normalize_for_compare(mount, is_windows);
        if path_matches_mount(&dir_norm, &m_norm) || path_matches_mount(&canon_norm, &m_norm) {
            let len = m_norm.len();
            if best.as_ref().is_none_or(|(_, _, b_len)| len > *b_len) {
                best = Some((mount.clone(), *avail, len));
            }
        }
    }
    best.map(|(m, a, _)| (m, a))
}

fn pick_longest_mount_prefix(
    dir_clean: &Path,
    dir_canonical: &Path,
    mounts: &[(PathBuf, u64)],
) -> Option<(PathBuf, u64)> {
    pick_longest_mount_prefix_with_os(dir_clean, dir_canonical, mounts, cfg!(windows))
}

impl StorageManager {
    #[allow(dead_code)]
    pub fn reset_sticky_drive() {
        let mut guard = match STICKY_DRIVE_CACHE.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *guard = None;
    }

    fn resolve_auto_root(config: &StorageConfig) -> Result<PathBuf, String> {
        let cached_opt = {
            let guard = match STICKY_DRIVE_CACHE.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            guard.clone()
        };

        if let Some(cached_root) = cached_opt {
            let target = cached_root.join("ClotchClips");
            if std::fs::create_dir_all(&target).is_ok()
                && Self::ensure_free_space(&target, config.min_free_gb).is_ok()
            {
                return Ok(cached_root);
            }
            Self::reset_sticky_drive();
        }

        let disks = Disks::new_with_refreshed_list();
        let min_bytes = config.min_free_gb.saturating_mul(1024 * 1024 * 1024);
        let candidates: Vec<DiskCandidate> = disks
            .list()
            .iter()
            .map(|d| DiskCandidate {
                mount: d.mount_point().to_path_buf(),
                available_bytes: d.available_space(),
                is_removable: d.is_removable(),
                fs_lower: d.file_system().to_string_lossy().to_ascii_lowercase(),
            })
            .collect();

        let home_dir = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let sys_drive = std::env::var("SystemDrive").ok();

        let ranked = rank_auto_root_candidates(
            &candidates,
            min_bytes,
            home_dir.as_deref(),
            sys_drive.as_deref(),
            cfg!(windows),
        );

        if ranked.is_empty() {
            return Err("no drive with enough free space".to_string());
        }

        for root in ranked {
            let clips_dir = root.join("ClotchClips");
            if std::fs::create_dir_all(&clips_dir).is_err() {
                continue;
            }
            let probe = clips_dir.join(format!(".clotch_probe_{}", std::process::id()));
            if std::fs::File::create(&probe).is_ok() {
                let _ = std::fs::remove_file(&probe);
                let mut guard = match STICKY_DRIVE_CACHE.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                *guard = Some(root.clone());
                return Ok(root);
            }
        }

        Err("no writable drive with enough free space".to_string())
    }

    pub fn sanitize_folder_name(name: &str) -> String {
        let forbidden = [
            '<', '>', ':', '"', '/', '\\', '|', '?', '*', ',', ';', '=', '[', ']', '@', '#',
            '!', '$', '%', '^', '&', '(', ')', '+', '~', '`',
        ];
        let mut out = String::with_capacity(name.len().min(40));
        let mut prev_underscore = false;
        for c in name.chars() {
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
            return "UnknownGame".to_string();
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
            return format!("Game_{trimmed}");
        }
        trimmed.to_string()
    }

    pub fn resolve_clips_root(config: &StorageConfig) -> Result<PathBuf, String> {
        // Android has one volume and the app owns exactly one directory in it.
        // There is no drive to rank and no partition to choose, so a custom
        // folder is honoured and anything else means "the app's own storage".
        #[cfg(target_os = "android")]
        {
            if let StorageMode::Custom(path) = &config.mode {
                if std::fs::create_dir_all(path).is_ok() {
                    return Ok(crate::core::shell::strip_verbatim_prefix(path));
                }
            }
            let files = crate::platform::android::bridge::files_dir().ok_or_else(|| {
                "Android files directory is unavailable".to_string()
            })?;
            let root = files.join("ClotchClips");
            std::fs::create_dir_all(&root)
                .map_err(|e| format!("cannot create {}: {e}", root.display()))?;
            return Ok(crate::core::shell::strip_verbatim_prefix(&root));
        }
        #[cfg(not(target_os = "android"))]
        {
        // Android resolves to the app's persistent files directory rather than
        // the system cache, so clips survive the system reclaiming space.
        let videos = crate::core::shell::default_clips_parent_dir();
        let documents = crate::core::shell::user_documents_dir();
        let exe_parent = crate::core::shell::current_exe_parent_dir();
        match &config.mode {
            StorageMode::Custom(path) => {
                Self::reset_sticky_drive();
                crate::core::shell::resolve_clips_root_with_candidates(
                    Some(path.as_path()),
                    videos.as_deref(),
                    documents.as_deref(),
                    exe_parent.as_deref(),
                )
            }
            StorageMode::AutoPartition => {
                if let Ok(root) = Self::resolve_auto_root(config) {
                    let target = root.join("ClotchClips");
                    if target.is_absolute() && std::fs::create_dir_all(&target).is_ok() {
                        let resolved = target
                            .canonicalize()
                            .map(|p| crate::core::shell::strip_verbatim_prefix(&p))
                            .unwrap_or_else(|_| crate::core::shell::strip_verbatim_prefix(&target));
                        return Ok(resolved);
                    }
                }
                crate::core::shell::resolve_clips_root_with_candidates(
                    None,
                    videos.as_deref(),
                    documents.as_deref(),
                    exe_parent.as_deref(),
                )
            }
        }
        }
    }

    pub fn resolve_clip_dir(
        config: &StorageConfig,
        base_override: Option<&Path>,
    ) -> Result<PathBuf, String> {
        if let Some(base) = base_override {
            let resolved_base = if base.is_absolute() {
                base.to_path_buf()
            } else {
                Self::resolve_clips_root(config)?.join(base)
            };
            std::fs::create_dir_all(&resolved_base)
                .map_err(|e| format!("failed to create dir: {e}"))?;
            return Ok(crate::core::shell::strip_verbatim_prefix(&resolved_base));
        }
        Self::resolve_clips_root(config)
    }

    pub fn resolve_game_clip_dir(
        config: &StorageConfig,
        game_name: &str,
        base_override: Option<&Path>,
    ) -> Result<PathBuf, String> {
        let safe_game = Self::sanitize_folder_name(game_name);
        let root = Self::resolve_clip_dir(config, base_override)?;
        let target = root.join(&safe_game);
        std::fs::create_dir_all(&target)
            .map_err(|e| format!("failed to create dir: {e}"))?;
        Ok(target)
    }

    pub fn resolve_cache_dir() -> PathBuf {
        let cached_opt = {
            let guard = match STICKY_DRIVE_CACHE.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            guard.clone()
        };
        if let Some(cached_root) = cached_opt {
            let cache_dir = cached_root.join("ClotchClips").join(".cache");
            if std::fs::create_dir_all(&cache_dir).is_ok() {
                return cache_dir;
            }
        }
        #[cfg(windows)]
        if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
            let cache_dir = PathBuf::from(local_appdata).join("Clotch").join("cache");
            if std::fs::create_dir_all(&cache_dir).is_ok() {
                return cache_dir;
            }
        }
        #[cfg(not(windows))]
        {
            if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
                if !xdg.is_empty() {
                    let cache_dir = PathBuf::from(xdg).join("clotch");
                    if std::fs::create_dir_all(&cache_dir).is_ok() {
                        return cache_dir;
                    }
                }
            }
            if let Some(home) = std::env::var_os("HOME") {
                if !home.is_empty() {
                    let cache_dir = PathBuf::from(home).join(".cache").join("clotch");
                    if std::fs::create_dir_all(&cache_dir).is_ok() {
                        return cache_dir;
                    }
                }
            }
        }
        let fallback = std::env::temp_dir().join("Clotch").join("cache");
        let _ = std::fs::create_dir_all(&fallback);
        fallback
    }

    pub fn purge_cache_dir() {
        let cache_dir = Self::resolve_cache_dir();
        if let Ok(entries) = std::fs::read_dir(&cache_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }

    pub fn purge_part_files_on_startup(config: &StorageConfig) -> usize {
        let mut removed = 0usize;
        let is_part = |p: &Path| -> bool {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("part"))
                    .unwrap_or(false)
        };
        if let Ok(base_clip_dir) = Self::resolve_clip_dir(config, None) {
            if let Ok(entries) = std::fs::read_dir(&base_clip_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if is_part(&p) {
                        if std::fs::remove_file(&p).is_ok() {
                            removed = removed.saturating_add(1);
                        }
                    } else if p.is_dir() {
                        if let Ok(sub_entries) = std::fs::read_dir(&p) {
                            for sub in sub_entries.flatten() {
                                let sp = sub.path();
                                if is_part(&sp) && std::fs::remove_file(&sp).is_ok() {
                                    removed = removed.saturating_add(1);
                                }
                            }
                        }
                    }
                }
            }
        }
        removed
    }

    pub fn purge_stale_tmp_files(config: &StorageConfig) {
        let cutoff = Duration::from_secs(600);
        let now = SystemTime::now();
        let is_stale_tmp = |p: &Path| -> bool {
            if !p.is_file() {
                return false;
            }
            let is_tmp_ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("tmp") || e.eq_ignore_ascii_case("part"))
                .unwrap_or(false);
            let is_discord_tmp = p
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("discord_tmp_") && n.ends_with(".mp4"))
                .unwrap_or(false);
            if !is_tmp_ext && !is_discord_tmp {
                return false;
            }
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|mtime| now.duration_since(mtime).ok())
                .map(|age| age > cutoff)
                .unwrap_or(false)
        };

        if let Ok(base_clip_dir) = Self::resolve_clip_dir(config, None) {
            if let Ok(entries) = std::fs::read_dir(&base_clip_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if is_stale_tmp(&p) {
                        let _ = std::fs::remove_file(&p);
                    } else if p.is_dir() {
                        if let Ok(sub_entries) = std::fs::read_dir(&p) {
                            for sub in sub_entries.flatten() {
                                let sp = sub.path();
                                if is_stale_tmp(&sp) {
                                    let _ = std::fs::remove_file(&sp);
                                }
                            }
                        }
                    }
                }
            }
        }

        let app_tmp_dir = crate::clips::resolve_tmp_dir();
        if let Ok(entries) = std::fs::read_dir(&app_tmp_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if is_stale_tmp(&p) {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
    }

    pub fn ensure_free_space(dir: &Path, min_free_gb: u64) -> Result<(), String> {
        let cache_mtx = DISK_SPACE_CHECK_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let key = (dir.to_path_buf(), min_free_gb);
        if let Ok(guard) = cache_mtx.lock() {
            if let Some(&(ts, passed, cached_avail)) = guard.get(&key) {
                if passed && ts.elapsed() < Duration::from_secs(15) {
                    return Ok(());
                }
                if !passed && ts.elapsed() < Duration::from_secs(3) {
                    return Err(format!(
                        "insufficient free disk space: {} GB available, {} GB required",
                        cached_avail / (1024 * 1024 * 1024),
                        min_free_gb
                    ));
                }
            }
        }

        let disks = Disks::new_with_refreshed_list();
        let min_bytes = min_free_gb.saturating_mul(1024 * 1024 * 1024);
        let dir_canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let dir_raw = dir_canonical.to_string_lossy();
        let dir_clean_str = dir_raw
            .strip_prefix(r"\\?\")
            .or_else(|| dir_raw.strip_prefix(r"\?"))
            .unwrap_or(&dir_raw);
        let dir_clean = Path::new(dir_clean_str);

        let mounts: Vec<(PathBuf, u64)> = disks
            .list()
            .iter()
            .map(|d| (d.mount_point().to_path_buf(), d.available_space()))
            .collect();

        if let Some((_, avail)) =
            pick_longest_mount_prefix(dir_clean, &dir_canonical, &mounts)
        {
            let passed = avail >= min_bytes;
            if let Ok(mut guard) = cache_mtx.lock() {
                if guard.len() > 64 {
                    guard.clear();
                }
                guard.insert(key, (Instant::now(), passed, avail));
            }
            if !passed {
                return Err(format!(
                    "insufficient free disk space: {} GB available, {} GB required",
                    avail / (1024 * 1024 * 1024),
                    min_free_gb
                ));
            }
            return Ok(());
        }

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            #[link(name = "kernel32")]
            extern "system" {
                fn GetDiskFreeSpaceExW(
                    lp_directory_name: *const u16,
                    lp_free_bytes_available_to_caller: *mut u64,
                    lp_total_number_of_bytes: *mut u64,
                    lp_total_number_of_free_bytes: *mut u64,
                ) -> i32;
            }
            let wide: Vec<u16> = dir_clean
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let mut free_avail: u64 = 0;
            let mut total_bytes: u64 = 0;
            let mut total_free: u64 = 0;
            let ok = unsafe {
                GetDiskFreeSpaceExW(
                    wide.as_ptr(),
                    &mut free_avail,
                    &mut total_bytes,
                    &mut total_free,
                ) != 0
            };
            if ok {
                let passed = free_avail >= min_bytes;
                if let Ok(mut guard) = cache_mtx.lock() {
                    if guard.len() > 64 {
                        guard.clear();
                    }
                    guard.insert(key, (Instant::now(), passed, free_avail));
                }
                if !passed {
                    return Err(format!(
                        "insufficient free disk space: {} GB available, {} GB required",
                        free_avail / (1024 * 1024 * 1024),
                        min_free_gb
                    ));
                }
                return Ok(());
            }
        }

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut should_warn = false;
        loop {
            let prev = LAST_STORAGE_WARN_EPOCH_SECS.load(Ordering::Acquire);
            if prev != 0 && now_secs.saturating_sub(prev) < 60 {
                break;
            }
            if LAST_STORAGE_WARN_EPOCH_SECS
                .compare_exchange(prev, now_secs.max(1), Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                should_warn = true;
                break;
            }
        }
        if should_warn {
            super::diag::log_line(
                "STORAGE_WARN",
                &format!("no matching disk mount for path={}", dir_clean.display()),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "clotch_storage_test_{}_{}_{}",
            name,
            std::process::id(),
            nanos
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn longest_mount_prefix_selection() {
        let mounts = vec![
            (PathBuf::from("/"), 100),
            (PathBuf::from("/mnt"), 200),
            (PathBuf::from("/mnt/games"), 300),
        ];
        let dir = Path::new("/mnt/games/ClotchClips/Valorant");
        let picked = pick_longest_mount_prefix(dir, dir, &mounts);
        assert_eq!(picked, Some((PathBuf::from("/mnt/games"), 300)));
    }

    #[test]
    fn test_mount_prefix() {
        let mounts = vec![
            (PathBuf::from(r"c:\"), 100),
            (PathBuf::from(r"C:\Foo"), 200),
        ];
        let dir_under_c = Path::new(r"C:\Users\Badr\Videos");
        let picked_c = pick_longest_mount_prefix_with_os(dir_under_c, dir_under_c, &mounts, true);
        assert_eq!(picked_c, Some((PathBuf::from(r"c:\"), 100)));

        let dir_foobar = Path::new(r"C:\FooBar\Clips");
        let picked_fb = pick_longest_mount_prefix_with_os(dir_foobar, dir_foobar, &mounts, true);
        assert_eq!(picked_fb, Some((PathBuf::from(r"c:\"), 100)));
    }

    #[test]
    fn test_rank_auto_roots() {
        let tmp = unique_temp_dir("rank_roots");
        let home = tmp.join("home");
        let existing_disk = tmp.join("disk_existing");
        let non_sys_big = tmp.join("disk_big");
        let non_sys_small = tmp.join("disk_small");
        let low_space = tmp.join("disk_low");
        let removable = tmp.join("disk_usb");
        std::fs::create_dir_all(existing_disk.join("ClotchClips")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&non_sys_big).unwrap();
        std::fs::create_dir_all(&non_sys_small).unwrap();

        let gb = 1024 * 1024 * 1024;
        let candidates = vec![
            DiskCandidate {
                mount: PathBuf::from("/"),
                available_bytes: 500 * gb,
                is_removable: false,
                fs_lower: "ext4".to_string(),
            },
            DiskCandidate {
                mount: PathBuf::from("/run/user/1000"),
                available_bytes: 500 * gb,
                is_removable: false,
                fs_lower: "tmpfs".to_string(),
            },
            DiskCandidate {
                mount: removable.clone(),
                available_bytes: 500 * gb,
                is_removable: true,
                fs_lower: "vfat".to_string(),
            },
            DiskCandidate {
                mount: low_space.clone(),
                available_bytes: 2 * gb,
                is_removable: false,
                fs_lower: "ext4".to_string(),
            },
            DiskCandidate {
                mount: non_sys_small.clone(),
                available_bytes: 50 * gb,
                is_removable: false,
                fs_lower: "ext4".to_string(),
            },
            DiskCandidate {
                mount: non_sys_big.clone(),
                available_bytes: 200 * gb,
                is_removable: false,
                fs_lower: "ext4".to_string(),
            },
            DiskCandidate {
                mount: existing_disk.clone(),
                available_bytes: 20 * gb,
                is_removable: false,
                fs_lower: "ext4".to_string(),
            },
        ];

        let ranked = rank_auto_root_candidates(
            &candidates,
            10 * gb,
            Some(&home),
            None,
            false,
        );
        assert_eq!(
            ranked,
            vec![existing_disk, non_sys_big, non_sys_small, home]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_purge_stale_tmp() {
        let root = unique_temp_dir("purge_tmp");
        let clip_dir = root.join("clips");
        let sub_dir = clip_dir.join("Valorant");
        std::fs::create_dir_all(&sub_dir).unwrap();

        let aged = SystemTime::now() - Duration::from_secs(900);
        let set_aged = |p: &Path| {
            let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
            f.set_modified(aged).unwrap();
        };

        let parent_tmp = root.join("keep_parent.tmp");
        std::fs::write(&parent_tmp, b"parent").unwrap();
        set_aged(&parent_tmp);

        let old_clip_tmp = clip_dir.join("old.tmp");
        std::fs::write(&old_clip_tmp, b"old").unwrap();
        set_aged(&old_clip_tmp);

        let old_sub_tmp = sub_dir.join("sub_old.tmp");
        std::fs::write(&old_sub_tmp, b"sub").unwrap();
        set_aged(&old_sub_tmp);

        let fresh_tmp = clip_dir.join("fresh.tmp");
        std::fs::write(&fresh_tmp, b"fresh").unwrap();

        let keep_mp4 = clip_dir.join("video.mp4");
        std::fs::write(&keep_mp4, b"mp4").unwrap();
        set_aged(&keep_mp4);

        let cfg = StorageConfig {
            mode: StorageMode::Custom(clip_dir.clone()),
            min_free_gb: 1,
        };
        StorageManager::purge_stale_tmp_files(&cfg);

        assert!(parent_tmp.exists());
        assert!(keep_mp4.exists());
        assert!(fresh_tmp.exists());
        assert!(!old_clip_tmp.exists());
        assert!(!old_sub_tmp.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_crash_part_file_ignored_by_scanner_and_cleaned_on_startup() {
        let root = unique_temp_dir("part_cleanup");
        let clip_dir = root.join("clips");
        let game_dir = clip_dir.join("Valorant");
        std::fs::create_dir_all(&game_dir).unwrap();

        let part_clip = game_dir.join("Valorant_multikill_1000.mp4.part");
        let valid_clip = game_dir.join("Valorant_kill_2000.mp4");
        std::fs::write(&part_clip, b"partial").unwrap();
        std::fs::write(&valid_clip, b"complete").unwrap();

        assert!(!crate::clips::is_scannable_clip_video_path(&part_clip));
        assert!(crate::clips::is_scannable_clip_video_path(&valid_clip));

        let cfg = StorageConfig {
            mode: StorageMode::Custom(clip_dir.clone()),
            min_free_gb: 1,
        };
        let removed = StorageManager::purge_part_files_on_startup(&cfg);
        assert_eq!(removed, 1);
        assert!(!part_clip.exists());
        assert!(valid_clip.exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
