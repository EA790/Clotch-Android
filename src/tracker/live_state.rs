#![allow(dead_code, unused_imports)]
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LiveGameStateSnapshot {
    pub active_game: String,
    pub phase: String,
    pub map: String,
    pub mode: String,
    pub hero_or_agent: String,
    pub weapon_or_loadout: String,
    pub player_identity: String,
    pub score_for: Option<i64>,
    pub score_against: Option<i64>,
    pub kills: u32,
    pub deaths: u32,
    pub assists: u32,
    pub headshots: u32,
    #[serde(default)]
    pub bodyshots: Option<u32>,
    #[serde(default)]
    pub legshots: Option<u32>,
    #[serde(default)]
    pub damage_dealt: Option<u32>,
    #[serde(default)]
    pub combat_score: Option<u32>,
    pub goals: u32,
    pub saves: u32,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub pid: Option<u32>,
}

impl Default for LiveGameStateSnapshot {
    fn default() -> Self {
        Self::idle()
    }
}

impl LiveGameStateSnapshot {
    pub fn idle() -> Self {
        Self {
            active_game: String::new(),
            phase: "IDLE".to_string(),
            map: String::new(),
            mode: String::new(),
            hero_or_agent: String::new(),
            weapon_or_loadout: String::new(),
            player_identity: String::new(),
            score_for: None,
            score_against: None,
            kills: 0,
            deaths: 0,
            assists: 0,
            headshots: 0,
            bodyshots: None,
            legshots: None,
            damage_dealt: None,
            combat_score: None,
            goals: 0,
            saves: 0,
            updated_at_ms: 0,
            pid: None,
        }
    }

    pub fn is_idle(&self) -> bool {
        self.active_game.trim().is_empty() || self.phase.eq_ignore_ascii_case("IDLE")
    }
}

struct LivePhaseRuntime {
    active_game: String,
    phase: String,
    pid: Option<u32>,
    updated_at_ms: u64,
}

impl Default for LivePhaseRuntime {
    fn default() -> Self {
        Self {
            active_game: String::new(),
            phase: "IDLE".to_string(),
            pid: None,
            updated_at_ms: 0,
        }
    }
}

fn live_phase_runtime() -> &'static std::sync::RwLock<LivePhaseRuntime> {
    static RUNTIME: std::sync::OnceLock<std::sync::RwLock<LivePhaseRuntime>> =
        std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| std::sync::RwLock::new(LivePhaseRuntime::default()))
}

fn current_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn is_pid_still_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code).is_ok();
        let _ = CloseHandle(handle);
        ok && exit_code == 259
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        true
    }
}

pub fn set_live_phase(game: &str, phase: &str, pid: Option<u32>) {
    let clean_game = game.trim();
    let clean_phase = phase.trim();
    if clean_game.is_empty()
        || clean_phase.is_empty()
        || clean_phase.eq_ignore_ascii_case("IDLE")
    {
        clear_live_phase();
        return;
    }
    if let Ok(mut guard) = live_phase_runtime().write() {
        guard.active_game = clean_game.to_string();
        guard.phase = clean_phase.to_ascii_uppercase();
        if pid.is_some() || guard.active_game.eq_ignore_ascii_case(clean_game) {
            if let Some(p) = pid {
                guard.pid = Some(p);
            }
        } else {
            guard.pid = pid;
        }
        guard.updated_at_ms = current_epoch_ms();
    }
}

pub fn clear_live_phase() {
    if let Ok(mut guard) = live_phase_runtime().write() {
        *guard = LivePhaseRuntime::default();
    }
}

pub fn current_live_phase_with_liveness<F>(is_pid_alive: F) -> String
where
    F: FnOnce(u32) -> bool,
{
    let snapshot = {
        let Ok(guard) = live_phase_runtime().read() else {
            return "IDLE".to_string();
        };
        (
            guard.active_game.clone(),
            guard.phase.clone(),
            guard.pid,
            guard.updated_at_ms,
        )
    };
    let (active_game, phase, pid, updated_at_ms) = snapshot;
    if active_game.trim().is_empty()
        || phase.trim().is_empty()
        || phase.eq_ignore_ascii_case("IDLE")
    {
        return "IDLE".to_string();
    }
    let stale_by_age = updated_at_ms > 0
        && current_epoch_ms().saturating_sub(updated_at_ms) > 6 * 3600 * 1000;
    let dead_by_pid = pid.is_some_and(|p| !is_pid_alive(p));
    if stale_by_age || dead_by_pid {
        clear_live_phase();
        return "IDLE".to_string();
    }
    phase
}

pub fn current_live_phase() -> String {
    current_live_phase_with_liveness(is_pid_still_alive)
}

#[cfg(test)]
std::thread_local! {
    static TEST_LIVE_STATE_PATH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_live_state_path_override(path: Option<PathBuf>) {
    TEST_LIVE_STATE_PATH.with(|cell| {
        *cell.borrow_mut() = path;
    });
}

pub fn resolve_live_game_state_path() -> PathBuf {
    #[cfg(test)]
    if let Some(p) = TEST_LIVE_STATE_PATH.with(|cell| cell.borrow().clone()) {
        return p;
    }
    if let Some(custom) = std::env::var_os("CLOTCH_LIVE_STATE_PATH") {
        let p = PathBuf::from(custom);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    #[cfg(test)]
    {
        let dir = std::env::temp_dir().join("clotch_unit_tests");
        let _ = std::fs::create_dir_all(&dir);
        return dir.join(format!("live_state_{}.json", std::process::id()));
    }
    #[cfg(not(test))]
    {
        if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
            let dir = PathBuf::from(local_appdata).join("Clotch");
            let _ = std::fs::create_dir_all(&dir);
            return dir.join("live_game_state.json");
        }
        PathBuf::from("live_game_state.json")
    }
}

pub fn persist_live_game_state_snapshot_to(path: &Path, snapshot: &LiveGameStateSnapshot) {
    if let Ok(body) = serde_json::to_string(snapshot) {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &body).is_ok() {
            if std::fs::rename(&tmp, path).is_err() {
                let _ = std::fs::write(path, body);
                let _ = std::fs::remove_file(&tmp);
            }
        } else {
            let _ = std::fs::write(path, body);
        }
    }
}

pub const COALESCED_LIVE_STATE_MIN_INTERVAL_MS: u64 = 200;

enum LiveStateCommand {
    Persist(PathBuf, LiveGameStateSnapshot),
    Clear(PathBuf),
    Shutdown,
}

struct LiveStateQueueInner {
    pending: Option<LiveStateCommand>,
    shutdown: bool,
}

struct CoalescedLiveStateSlot {
    state: std::sync::Mutex<LiveStateQueueInner>,
    cvar: std::sync::Condvar,
    worker: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

fn coalesced_live_state_slot() -> &'static std::sync::Arc<CoalescedLiveStateSlot> {
    static SLOT: std::sync::OnceLock<std::sync::Arc<CoalescedLiveStateSlot>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| {
        let slot = std::sync::Arc::new(CoalescedLiveStateSlot {
            state: std::sync::Mutex::new(LiveStateQueueInner {
                pending: None,
                shutdown: false,
            }),
            cvar: std::sync::Condvar::new(),
            worker: std::sync::Mutex::new(None),
        });
        let worker_slot = std::sync::Arc::clone(&slot);
        let handle = std::thread::Builder::new()
            .name("clotch-live-state-writer".into())
            .spawn(move || {
                #[cfg(windows)]
                unsafe {
                    use windows::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                    };
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                }
                let min_interval =
                    std::time::Duration::from_millis(COALESCED_LIVE_STATE_MIN_INTERVAL_MS);
                let mut last_write = std::time::Instant::now()
                    .checked_sub(min_interval)
                    .unwrap_or_else(std::time::Instant::now);
                loop {
                    let cmd = {
                        let mut guard = match worker_slot.state.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        while guard.pending.is_none() && !guard.shutdown {
                            guard = match worker_slot.cvar.wait(guard) {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                        }
                        if let Some(c) = guard.pending.take() {
                            c
                        } else {
                            break;
                        }
                    };
                    match cmd {
                        LiveStateCommand::Shutdown => break,
                        LiveStateCommand::Clear(path) => {
                            persist_live_game_state_snapshot_to(&path, &LiveGameStateSnapshot::idle());
                            last_write = std::time::Instant::now();
                        }
                        LiveStateCommand::Persist(target_path, snap) => {
                            let elapsed = last_write.elapsed();
                            if elapsed < min_interval {
                                let wait_rem = min_interval - elapsed;
                                let mut guard = match worker_slot.state.lock() {
                                    Ok(g) => g,
                                    Err(p) => p.into_inner(),
                                };
                                let (g, _) = match worker_slot.cvar.wait_timeout(guard, wait_rem) {
                                    Ok(res) => res,
                                    Err(p) => p.into_inner(),
                                };
                                guard = g;
                                match guard.pending.take() {
                                    Some(LiveStateCommand::Shutdown) => break,
                                    Some(LiveStateCommand::Clear(path)) => {
                                        drop(guard);
                                        persist_live_game_state_snapshot_to(
                                            &path,
                                            &LiveGameStateSnapshot::idle(),
                                        );
                                        last_write = std::time::Instant::now();
                                        continue;
                                    }
                                    Some(LiveStateCommand::Persist(newer_path, newer)) => {
                                        drop(guard);
                                        persist_live_game_state_snapshot_to(&newer_path, &newer);
                                        last_write = std::time::Instant::now();
                                        continue;
                                    }
                                    None => {
                                        if guard.shutdown {
                                            drop(guard);
                                            persist_live_game_state_snapshot_to(&target_path, &snap);
                                            break;
                                        }
                                    }
                                }
                            }
                            persist_live_game_state_snapshot_to(&target_path, &snap);
                            last_write = std::time::Instant::now();
                        }
                    }
                }
            })
            .ok();
        if let Ok(mut w) = slot.worker.lock() {
            *w = handle;
        }
        slot
    })
}

pub fn persist_live_game_state_snapshot(snapshot: &LiveGameStateSnapshot) {
    if snapshot.is_idle() {
        clear_live_phase();
    } else {
        set_live_phase(&snapshot.active_game, &snapshot.phase, snapshot.pid);
    }
    let target_path = resolve_live_game_state_path();
    if cfg!(test) {
        let slot = coalesced_live_state_slot();
        if let Ok(mut guard) = slot.state.lock() {
            guard.pending = None;
        }
        persist_live_game_state_snapshot_to(&target_path, snapshot);
        return;
    }
    let slot = coalesced_live_state_slot();
    if let Ok(mut guard) = slot.state.lock() {
        if !guard.shutdown {
            guard.pending = Some(LiveStateCommand::Persist(target_path, snapshot.clone()));
            slot.cvar.notify_one();
        }
    }
}

pub fn clear_live_game_state_snapshot_at(path: &Path) {
    clear_live_phase();
    if cfg!(test) {
        let slot = coalesced_live_state_slot();
        if let Ok(mut guard) = slot.state.lock() {
            guard.pending = None;
        }
        persist_live_game_state_snapshot_to(path, &LiveGameStateSnapshot::idle());
        return;
    }
    let slot = coalesced_live_state_slot();
    if let Ok(mut guard) = slot.state.lock() {
        if !guard.shutdown {
            guard.pending = Some(LiveStateCommand::Clear(path.to_path_buf()));
            slot.cvar.notify_one();
            return;
        }
    }
    persist_live_game_state_snapshot_to(path, &LiveGameStateSnapshot::idle());
}

pub fn clear_live_game_state_snapshot() {
    let path = resolve_live_game_state_path();
    clear_live_game_state_snapshot_at(&path);
}

pub fn shutdown_live_state_writer() {
    let slot = coalesced_live_state_slot();
    if let Ok(mut guard) = slot.state.lock() {
        guard.shutdown = true;
        guard.pending = Some(LiveStateCommand::Shutdown);
        slot.cvar.notify_all();
    }
    if let Ok(mut w) = slot.worker.lock() {
        if let Some(handle) = w.take() {
            let _ = handle.join();
        }
    }
}

pub fn load_live_game_state_snapshot_from<F>(
    path: &Path,
    is_alive: F,
) -> Option<LiveGameStateSnapshot>
where
    F: FnOnce(&str, Option<u32>) -> bool,
{
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return Some(LiveGameStateSnapshot::idle()),
    };
    let snap: LiveGameStateSnapshot = match serde_json::from_str(&raw) {
        Ok(s) => s,
        Err(_) => return Some(LiveGameStateSnapshot::idle()),
    };
    if snap.is_idle() {
        return Some(LiveGameStateSnapshot::idle());
    }
    if is_alive(&snap.active_game, snap.pid) {
        Some(snap)
    } else {
        let idle = LiveGameStateSnapshot::idle();
        persist_live_game_state_snapshot_to(path, &idle);
        Some(idle)
    }
}

pub fn load_live_game_state_snapshot() -> Option<LiveGameStateSnapshot> {
    let path = resolve_live_game_state_path();
    load_live_game_state_snapshot_from(&path, crate::tracker::event_bus::is_game_process_alive)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_state_replaces_ttl_with_process_liveness_and_clears_to_idle() {
        let path = std::env::temp_dir().join(format!(
            "clotch_live_state_test_{}.json",
            crate::tracker::event_bus::now_ms()
        ));
        let active = LiveGameStateSnapshot {
            active_game: "cs2".to_string(),
            phase: "LIVE".to_string(),
            map: "Dust II".to_string(),
            mode: "Competitive".to_string(),
            hero_or_agent: String::new(),
            weapon_or_loadout: "AK-47".to_string(),
            player_identity: "PlayerOne".to_string(),
            score_for: Some(7),
            score_against: Some(5),
            kills: 14,
            deaths: 8,
            assists: 3,
            headshots: 9,
            bodyshots: None,
            legshots: None,
            damage_dealt: None,
            combat_score: None,
            goals: 0,
            saves: 0,
            updated_at_ms: 1_000,
            pid: Some(4242),
        };
        persist_live_game_state_snapshot_to(&path, &active);

        let alive_snap = load_live_game_state_snapshot_from(&path, |game, pid| {
            game == "cs2" && pid == Some(4242)
        })
        .unwrap();
        assert!(!alive_snap.is_idle());
        assert_eq!(alive_snap.active_game, "cs2");
        assert_eq!(alive_snap.phase, "LIVE");
        assert_eq!(alive_snap.bodyshots, None);
        assert_eq!(alive_snap.legshots, None);

        let dead_snap = load_live_game_state_snapshot_from(&path, |_, _| false).unwrap();
        assert!(dead_snap.is_idle());
        assert_eq!(dead_snap.phase, "IDLE");
        assert!(dead_snap.active_game.is_empty());

        set_live_phase("valorant", "INGAME", Some(4242));
        assert_eq!(current_live_phase_with_liveness(|p| p == 4242), "INGAME");
        assert_eq!(current_live_phase_with_liveness(|_| false), "IDLE");

        set_live_phase("valorant", "MENUS", None);
        assert_eq!(current_live_phase_with_liveness(|_| true), "MENUS");
        clear_live_phase();
        assert_eq!(current_live_phase_with_liveness(|_| true), "IDLE");

        let _ = std::fs::remove_file(&path);
    }
}