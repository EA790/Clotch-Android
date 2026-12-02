#![allow(dead_code, unused_imports, non_camel_case_types, non_snake_case)]
use super::super::{
    fill_gap, group_process_sessions, is_forbidden_stem_capture_root,
    is_known_priority_stem_app, is_process_loopback_build_supported,
    query_windows_build_number, record_stem_failure_reason, soft_limit_sample,
    AudioInputDeviceInfo, DiscoveredStemGroup, DynamicStemChunk, ProcessLoopbackError,
    GLOBAL_STEM_MEMORY_BYTES, MAX_DYNAMIC_APP_STEMS,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eRender, EDataFlow, IAudioCaptureClient,
    IAudioClient, IAudioRenderClient, IAudioSessionControl, IAudioSessionControl2,
    IAudioSessionEnumerator, IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
    PROCESS_QUERY_LIMITED_INFORMATION,
};


use super::*;

pub struct DynamicAppStemCapture {
    pub id: String,
    pub executable: String,
    pub display_name: String,
    pub icon_path: Option<String>,
    pub root_pid: u32,
    pub captures: Vec<ProcessLoopbackCapture>,
    pub activated_at: Instant,
    pub last_audible: Instant,
    pub last_packet_instant: Instant,
    pub last_sample: (f32, f32),
    pub underrun_count: u64,
    pub silent_chunk_streak: u64,
    pub queue: VecDeque<(f32, f32)>,
}

pub struct AudioSessionSeparator {
    session_mgr: Option<IAudioSessionManager2>,
    comms_session_mgr: Option<IAudioSessionManager2>,
    cached_meters: Vec<(u32, String, IAudioMeterInformation, bool)>,
    cached_parent_map: HashMap<u32, (u32, String)>,
    cached_pid_exe_map: HashMap<u32, String>,
    failed_pids: HashMap<u32, Instant>,
    pending_activations: HashMap<
        u32,
        std::sync::mpsc::Receiver<Result<ProcessLoopbackCapture, ProcessLoopbackError>>,
    >,
    pending_metadata: HashMap<String, std::sync::mpsc::Receiver<(String, Option<String>)>>,
    metadata_attempted_keys: HashMap<String, String>,
    parent_map_refresh_rx: Option<
        std::sync::mpsc::Receiver<(HashMap<u32, (u32, String)>, HashMap<u32, String>)>,
    >,
    last_refresh: Instant,
    last_topology_refresh: Instant,
    last_poll_tick: Option<Instant>,
    last_active_pid: Option<u32>,
    stems: Vec<DynamicAppStemCapture>,
    idle_timeout: Duration,
    smooth_game: f32,
    smooth_discord: f32,
    smooth_other: f32,
}

unsafe impl Send for AudioSessionSeparator {}

impl Drop for AudioSessionSeparator {
    fn drop(&mut self) {
        self.stems.clear();
        self.cached_meters.clear();
        self.pending_activations.clear();
        self.pending_metadata.clear();
        self.metadata_attempted_keys.clear();
        self.parent_map_refresh_rx = None;
        self.session_mgr = None;
        self.comms_session_mgr = None;
        GLOBAL_STEM_MEMORY_BYTES.store(0, Ordering::Relaxed);
    }
}

impl Default for AudioSessionSeparator {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioSessionSeparator {
    pub fn new() -> Self {
        Self {
            session_mgr: None,
            comms_session_mgr: None,
            cached_meters: Vec::new(),
            cached_parent_map: HashMap::new(),
            cached_pid_exe_map: HashMap::new(),
            failed_pids: HashMap::new(),
            pending_activations: HashMap::new(),
            pending_metadata: HashMap::new(),
            metadata_attempted_keys: HashMap::new(),
            parent_map_refresh_rx: None,
            last_refresh: Instant::now() - Duration::from_secs(10),
            last_topology_refresh: Instant::now() - Duration::from_secs(10),
            last_poll_tick: None,
            last_active_pid: None,
            stems: Vec::new(),
            idle_timeout: Duration::from_secs(crate::core::config::DEFAULT_STEM_IDLE_TIMEOUT_SECS),
            smooth_game: 1.0,
            smooth_discord: 0.0,
            smooth_other: 0.0,
        }
    }

    pub fn clear_all_stems(&mut self) {
        self.stems.clear();
        self.pending_activations.clear();
        self.pending_metadata.clear();
        self.metadata_attempted_keys.clear();
        self.last_poll_tick = None;
        GLOBAL_STEM_MEMORY_BYTES.store(0, Ordering::Relaxed);
    }

    pub(crate) fn refresh_sessions(&mut self) {
        self.cached_meters.clear();
        unsafe {
            if self.session_mgr.is_none() {
                ensure_coinit();
                let Ok(enumerator) = create_enumerator() else {
                    return;
                };
                let Ok(dev) = get_default_device(&enumerator, eRender) else {
                    return;
                };
                let console_id = get_device_id(&dev).unwrap_or_default();
                let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                    return;
                };
                self.session_mgr = Some(mgr);
                self.comms_session_mgr = None;
                if let Ok(comms_dev) = enumerator.GetDefaultAudioEndpoint(eRender, eCommunications) {
                    let comms_id = get_device_id(&comms_dev).unwrap_or_default();
                    if !comms_id.is_empty() && !comms_id.eq_ignore_ascii_case(&console_id) {
                        if let Ok(cmgr) = comms_dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) {
                            self.comms_session_mgr = Some(cmgr);
                        }
                    }
                }
            }

            let mut seen_pids = HashSet::new();
            let cached_pid_exe_map = &mut self.cached_pid_exe_map;
            let cached_meters = &mut self.cached_meters;
            let mut collect_from_mgr = |mgr_opt: &mut Option<IAudioSessionManager2>| {
                let Some(ref mgr) = *mgr_opt else {
                    return;
                };
                let Ok(session_enum): Result<IAudioSessionEnumerator, _> =
                    mgr.GetSessionEnumerator()
                else {
                    *mgr_opt = None;
                    return;
                };
                let Ok(count) = session_enum.GetCount() else {
                    return;
                };
                for idx in 0..count.min(64) {
                    let Ok(ctrl) = session_enum.GetSession(idx) else {
                        continue;
                    };
                    let is_active_state = ctrl
                        .GetState()
                        .map(|st| st.0 == 1)
                        .unwrap_or(false);
                    let pid = ctrl
                        .cast::<IAudioSessionControl2>()
                        .ok()
                        .and_then(|c2| c2.GetProcessId().ok())
                        .unwrap_or(0);
                    if pid != 0 && pid != std::process::id() && seen_pids.insert(pid) {
                        if let Ok(meter) = ctrl.cast::<IAudioMeterInformation>() {
                            let exe = if let Some(cached) = cached_pid_exe_map.get(&pid) {
                                cached.clone()
                            } else {
                                let queried = query_pid_exe_lower(pid);
                                cached_pid_exe_map.insert(pid, queried.clone());
                                queried
                            };
                            if !exe.is_empty() && !super::super::is_system_or_shell_process(&exe) {
                                cached_meters.push((pid, exe, meter, is_active_state));
                            }
                        }
                    }
                }
            };

            collect_from_mgr(&mut self.session_mgr);
            collect_from_mgr(&mut self.comms_session_mgr);
        }
    }

    pub(crate) fn poll_pending_activation(
        pending_activations: &mut HashMap<
            u32,
            std::sync::mpsc::Receiver<Result<ProcessLoopbackCapture, ProcessLoopbackError>>,
        >,
        failed_pids: &mut HashMap<u32, Instant>,
        rpid: u32,
        exe_hint: &str,
        now: Instant,
    ) -> Option<ProcessLoopbackCapture> {
        if super::loopback_policy::is_loopback_policy_enabled() {
            return super::loopback_policy::poll_pending_activation_with_policy(
                pending_activations,
                failed_pids,
                rpid,
                exe_hint,
                now,
            );
        }
        if let Some(rx) = pending_activations.get(&rpid) {
            match rx.try_recv() {
                Ok(Ok(cap)) => {
                    pending_activations.remove(&rpid);
                    failed_pids.remove(&rpid);
                    crate::recorder::diag::log_line(
                        "AUDIO_STEMS",
                        &format!("activated process loopback pid={rpid} exe={exe_hint}"),
                    );
                    return Some(cap);
                }
                Ok(Err(err)) => {
                    pending_activations.remove(&rpid);
                    failed_pids.insert(rpid, now);
                    let msg = format!(
                        "process loopback activation failed for pid={rpid} exe={exe_hint}: {err}"
                    );
                    crate::recorder::diag::log_line("AUDIO_STEMS_WARN", &msg);
                    record_stem_failure_reason(Some(msg));
                    return None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    pending_activations.remove(&rpid);
                    failed_pids.insert(rpid, now);
                    let msg = format!(
                        "process loopback activation channel disconnected for pid={rpid} exe={exe_hint}"
                    );
                    crate::recorder::diag::log_line("AUDIO_STEMS_WARN", &msg);
                    record_stem_failure_reason(Some(msg));
                    return None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    return None;
                }
            }
        }
        if !failed_pids.contains_key(&rpid) {
            let (tx, rx) = std::sync::mpsc::channel();
            pending_activations.insert(rpid, rx);
            let _ = std::thread::Builder::new()
                .name("clotch-stem-activate".into())
                .spawn(move || {
                let _ = tx.send(ProcessLoopbackCapture::new_include_tree(rpid));
            });
        }
        None
    }

    pub(crate) fn poll_dynamic_stems(
        &mut self,
        active_pid_filter: Option<u32>,
        active_game_name: Option<&str>,
    ) {
        let now_tick = Instant::now();
        if let Some(prev_tick) = self.last_poll_tick {
            if now_tick.duration_since(prev_tick) < Duration::from_micros(900) {
                return;
            }
        }
        self.last_poll_tick = Some(now_tick);

        let build_num = query_windows_build_number();
        if !is_process_loopback_build_supported(build_num) {
            let reason = format!(
                "Windows build {build_num} is below minimum build {} for process loopback",
                super::super::MIN_PROCESS_LOOPBACK_WINDOWS_BUILD
            );
            if super::super::last_stem_failure_reason().as_deref() != Some(reason.as_str()) {
                crate::recorder::diag::log_line("AUDIO_STEMS_WARN", &reason);
                record_stem_failure_reason(Some(reason));
            }
            return;
        }

        let mut topology_just_arrived = false;
        let topology_recv = self.parent_map_refresh_rx.as_ref().map(|rx| rx.try_recv());
        match topology_recv {
            Some(Ok((pmap, emap))) => {
                self.cached_parent_map = pmap;
                self.cached_pid_exe_map = emap;
                self.parent_map_refresh_rx = None;
                self.refresh_sessions();
                topology_just_arrived = true;
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                self.parent_map_refresh_rx = None;
            }
            _ => {}
        }

        let meta_keys: Vec<String> = self.pending_metadata.keys().cloned().collect();
        for stem_id in meta_keys {
            let poll_res = self.pending_metadata.get(&stem_id).map(|rx| rx.try_recv());
            match poll_res {
                Some(Ok((disp, icon))) => {
                    if let Some(st) = self.stems.iter_mut().find(|s| s.id == stem_id) {
                        if !disp.is_empty() && st.id != "game" {
                            st.display_name = disp;
                        }
                        if icon.is_some() {
                            st.icon_path = icon;
                        }
                    }
                    self.pending_metadata.remove(&stem_id);
                }
                Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                    self.pending_metadata.remove(&stem_id);
                }
                _ => {}
            }
        }

        let pid_changed = self.last_active_pid != active_pid_filter;
        self.last_active_pid = active_pid_filter;
        let refresh_elapsed = self.last_refresh.elapsed();
        let should_refresh_topology = pid_changed
            || refresh_elapsed >= Duration::from_millis(2500)
            || (self.cached_meters.is_empty() && refresh_elapsed >= Duration::from_millis(1000));
        if should_refresh_topology {
            self.last_refresh = Instant::now();
            self.refresh_sessions();
            if (self.cached_parent_map.is_empty()
                || self.cached_pid_exe_map.is_empty()
                || pid_changed
                || self.last_topology_refresh.elapsed() >= Duration::from_millis(5000))
                && self.parent_map_refresh_rx.is_none()
            {
                self.last_topology_refresh = Instant::now();
                let (tx, rx) = std::sync::mpsc::channel();
                self.parent_map_refresh_rx = Some(rx);
                let _ = std::thread::Builder::new()
                .name("clotch-stem-topo".into())
                .spawn(move || {
                    let _ = tx.send(query_process_topology());
                });
            }
        }
        let now = Instant::now();
        if should_refresh_topology || topology_just_arrived || !self.pending_activations.is_empty() {

        let mut sessions_with_peaks = Vec::with_capacity(self.cached_meters.len() + 1);
        let mut active_session_pids = HashSet::new();
        unsafe {
            for (pid, exe, meter, is_active_state) in &self.cached_meters {
                let peak = meter.GetPeakValue().unwrap_or(0.0);
                sessions_with_peaks.push((*pid, exe.clone(), peak));
                if *is_active_state || peak > 0.0001 {
                    active_session_pids.insert(*pid);
                }
            }
        }

        let resolve_game_exe = |gpid: u32,
                                exe_map: &HashMap<u32, String>,
                                game_name: Option<&str>|
         -> String {
            let mut gexe = exe_map.get(&gpid).cloned().unwrap_or_default();
            if gexe.is_empty() {
                if let Some(gn) = game_name
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("Desktop"))
                {
                    let san = crate::clips::metadata::sanitize_stem_id(gn);
                    if !san.is_empty() {
                        gexe = format!("{san}.exe");
                    }
                }
            }
            gexe
        };

        if let Some(gpid) = active_pid_filter.filter(|&p| p != 0 && p != std::process::id()) {
            if !sessions_with_peaks.iter().any(|(p, _, _)| *p == gpid) {
                let gexe = resolve_game_exe(gpid, &self.cached_pid_exe_map, active_game_name);
                if !gexe.is_empty() && !is_forbidden_stem_capture_root(&gexe) {
                    sessions_with_peaks.push((gpid, gexe, 0.01));
                    active_session_pids.insert(gpid);
                }
            }
        }

        let mut groups = group_process_sessions(
            &sessions_with_peaks,
            &self.cached_parent_map,
            active_pid_filter,
            active_game_name,
        );

        if !groups.iter().any(|g| g.id == "game") {
            if let Some(gpid) = active_pid_filter.filter(|&p| p != 0 && p != std::process::id()) {
                let gexe = resolve_game_exe(gpid, &self.cached_pid_exe_map, active_game_name);
                if !gexe.is_empty() && !is_forbidden_stem_capture_root(&gexe) {
                    groups.insert(
                        0,
                        DiscoveredStemGroup {
                            id: "game".to_string(),
                            name: active_game_name
                                .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("Desktop"))
                                .unwrap_or("Game")
                                .to_string(),
                            exe: gexe,
                            root_pid: gpid,
                            root_pids: vec![gpid],
                            pids: vec![gpid],
                        },
                    );
                    active_session_pids.insert(gpid);
                }
            }
        }

        let now = Instant::now();
        self.failed_pids
            .retain(|_, failed_at| now.duration_since(*failed_at) < Duration::from_secs(4));

        for grp in &groups {
            let max_peak = sessions_with_peaks
                .iter()
                .filter(|(pid, _, _)| grp.pids.contains(pid))
                .map(|(_, _, p)| *p)
                .fold(0.0f32, f32::max);
            let session_state_active = grp
                .pids
                .iter()
                .any(|p| active_session_pids.contains(p));
            let priority_app = is_known_priority_stem_app(&grp.id, &grp.exe);

            let should_activate = grp.id == "game"
                || grp.id == "discord"
                || max_peak > 0.0001
                || (session_state_active && priority_app)
                || session_state_active;

            if should_activate {
                if let Some(pos) = self.stems.iter().position(|s| s.id == grp.id) {
                    let st = &mut self.stems[pos];
                    if max_peak > 0.0001 || (session_state_active && priority_app) {
                        st.last_audible = now;
                    }
                    if grp.id == "game" && !grp.name.is_empty() && grp.name != "Game" {
                        st.display_name = grp.name.clone();
                    }
                    let stem_pid_changed = grp.root_pid != 0 && st.root_pid != grp.root_pid;
                    if stem_pid_changed {
                        st.root_pid = grp.root_pid;
                        if !grp.exe.is_empty() {
                            st.executable = grp.exe.clone();
                        }
                    }
                    let exe_key = grp.exe.to_ascii_lowercase();
                    let attempted_key = self.metadata_attempted_keys.get(&grp.id).map(String::as_str);
                    if st.icon_path.is_none()
                        && !self.pending_metadata.contains_key(&grp.id)
                        && grp.root_pid != 0
                        && !exe_key.is_empty()
                        && attempted_key != Some(exe_key.as_str())
                    {
                        self.metadata_attempted_keys
                            .insert(grp.id.clone(), exe_key);
                        let (tx, rx) = std::sync::mpsc::channel();
                        self.pending_metadata.insert(grp.id.clone(), rx);
                        let meta_pid = grp.root_pid;
                        let meta_exe = grp.exe.clone();
                        let _ = std::thread::Builder::new()
                .name("clotch-stem-meta".into())
                .spawn(move || {
                            let _ = tx.send(extract_friendly_name_and_icon(
                                meta_pid,
                                &meta_exe,
                            ));
                        });
                    }
                    if !self.cached_pid_exe_map.is_empty() {
                        st.captures.retain(|c| {
                            let tpid = c.target_pid();
                            self.cached_pid_exe_map.contains_key(&tpid)
                                || active_session_pids.contains(&tpid)
                        });
                    }
                    for &rpid in &grp.root_pids {
                        if rpid == 0
                            || self.failed_pids.contains_key(&rpid)
                            || st.captures.iter().any(|c| {
                                let existing = c.target_pid();
                                existing == rpid
                                    || is_pid_descendant_of(
                                        rpid,
                                        existing,
                                        &self.cached_parent_map,
                                    )
                            })
                        {
                            continue;
                        }
                        if st.captures.len() >= 3 {
                            break;
                        }
                        if let Some(cap) = Self::poll_pending_activation(
                            &mut self.pending_activations,
                            &mut self.failed_pids,
                            rpid,
                            &grp.exe,
                            now,
                        ) {
                            st.captures.retain(|c| {
                                !is_pid_descendant_of(
                                    c.target_pid(),
                                    rpid,
                                    &self.cached_parent_map,
                                )
                            });
                            st.captures.push(cap);
                        }
                    }
                } else if self.stems.len() < MAX_DYNAMIC_APP_STEMS {
                    let mut eligible_pids: Vec<u32> = Vec::with_capacity(3);
                    for &rpid in &grp.root_pids {
                        if rpid == 0 || self.failed_pids.contains_key(&rpid) {
                            continue;
                        }
                        if eligible_pids.iter().any(|&ep| {
                            ep == rpid
                                || is_pid_descendant_of(rpid, ep, &self.cached_parent_map)
                        }) {
                            continue;
                        }
                        eligible_pids.retain(|&ep| {
                            !is_pid_descendant_of(ep, rpid, &self.cached_parent_map)
                        });
                        eligible_pids.push(rpid);
                        if eligible_pids.len() >= 3 {
                            break;
                        }
                    }
                    if !eligible_pids.is_empty() {
                        let mut captures = Vec::new();
                        for rpid in eligible_pids {
                            if let Some(cap) = Self::poll_pending_activation(
                                &mut self.pending_activations,
                                &mut self.failed_pids,
                                rpid,
                                &grp.exe,
                                now,
                            ) {
                                captures.push(cap);
                            }
                        }
                        if !captures.is_empty() {
                            let default_disp = if !grp.name.is_empty() {
                                grp.name.clone()
                            } else {
                                let stem = grp
                                    .exe
                                    .strip_suffix(".exe")
                                    .or_else(|| grp.exe.strip_suffix(".EXE"))
                                    .unwrap_or(&grp.exe);
                                let mut cap_name = stem.to_string();
                                if let Some(first) = cap_name.get_mut(0..1) {
                                    first.make_ascii_uppercase();
                                }
                                cap_name
                            };
                            self.stems.push(DynamicAppStemCapture {
                                id: grp.id.clone(),
                                executable: grp.exe.clone(),
                                display_name: default_disp,
                                icon_path: None,
                                root_pid: grp.root_pid,
                                captures,
                                activated_at: now,
                                last_audible: now,
                                last_packet_instant: now,
                                last_sample: (0.0, 0.0),
                                underrun_count: 0,
                                silent_chunk_streak: 0,
                                queue: VecDeque::with_capacity(MAX_STEM_QUEUE_FRAMES),
                            });
                            if !self.pending_metadata.contains_key(&grp.id) {
                                self.metadata_attempted_keys
                                    .insert(grp.id.clone(), grp.exe.to_ascii_lowercase());
                                let (tx, rx) = std::sync::mpsc::channel();
                                self.pending_metadata.insert(grp.id.clone(), rx);
                                let meta_pid = grp.root_pid;
                                let meta_exe = grp.exe.clone();
                                let _ = std::thread::Builder::new()
                .name("clotch-stem-meta-new".into())
                .spawn(move || {
                                    let _ = tx.send(extract_friendly_name_and_icon(
                                        meta_pid,
                                        &meta_exe,
                                    ));
                                });
                            }
                        }
                    }
                }
            }
        }

        let timeout = self.idle_timeout.max(STEM_ACTIVATION_HYSTERESIS);
        self.stems.retain(|st| {
            !st.captures.is_empty()
                && (st.id == "game"
                    || st.id == "discord"
                    || now.duration_since(st.activated_at) < STEM_ACTIVATION_HYSTERESIS
                    || now.duration_since(st.last_audible) < timeout
                    || !st.queue.is_empty())
        });
        self.pending_activations.retain(|rpid, _| {
            groups.iter().any(|g| g.root_pids.contains(rpid))
                || self.stems.iter().any(|s| {
                    s.root_pid == *rpid || s.captures.iter().any(|c| c.target_pid() == *rpid)
                })
        });
        self.pending_metadata
            .retain(|stem_id, _| self.stems.iter().any(|s| &s.id == stem_id));
        self.metadata_attempted_keys
            .retain(|stem_id, _| self.stems.iter().any(|s| &s.id == stem_id));
        }

        for st in &mut self.stems {
            let mut appended = 0usize;
            let mut chunk_has_signal = false;
            if st.captures.len() == 1 {
                if let Ok(frames) = st.captures[0].read_frames() {
                    appended = frames.len();
                    for f in frames {
                        if f.0.abs() > 0.0001 || f.1.abs() > 0.0001 {
                            chunk_has_signal = true;
                        }
                        st.queue.push_back(f);
                    }
                }
            } else if st.captures.len() > 1 {
                let mut multi_frames: Vec<Vec<(f32, f32)>> = Vec::with_capacity(st.captures.len());
                let mut max_f = 0usize;
                for cap in &mut st.captures {
                    if let Ok(frames) = cap.read_frames() {
                        if frames.len() > max_f {
                            max_f = frames.len();
                        }
                        multi_frames.push(frames);
                    }
                }
                appended = max_f;
                for i in 0..max_f {
                    let mut l_sum = 0.0f32;
                    let mut r_sum = 0.0f32;
                    for mf in &multi_frames {
                        if let Some(&(l, r)) = mf.get(i) {
                            l_sum += l;
                            r_sum += r;
                        }
                    }
                    let sample = (soft_limit_sample(l_sum), soft_limit_sample(r_sum));
                    if sample.0.abs() > 0.0001 || sample.1.abs() > 0.0001 {
                        chunk_has_signal = true;
                    }
                    st.queue.push_back(sample);
                }
            }
            if appended > 0 {
                st.last_packet_instant = now;
                if chunk_has_signal {
                    st.last_audible = now;
                }
            }
            while st.queue.len() > 4096 {
                st.queue.pop_front();
            }
        }

        GLOBAL_STEM_MEMORY_BYTES.store(self.current_memory_usage_bytes(), Ordering::Relaxed);
    }

    pub(crate) fn has_ready_stem_chunk(
        &self,
        target_frames: usize,
        master_buffered_frames: usize,
    ) -> bool {
        if self.stems.is_empty() || master_buffered_frames >= 1536 {
            return true;
        }
        let now = Instant::now();
        for st in &self.stems {
            if st.id == "game"
                && st.queue.len() < target_frames
                && now.duration_since(st.last_audible) < Duration::from_millis(500)
            {
                let since_pkt_ms = now.duration_since(st.last_packet_instant).as_millis() as u64;
                if since_pkt_ms < 12 {
                    return false;
                }
            }
        }
        true
    }

    fn fill_underrun_fade_silence(
        queue: &mut VecDeque<(f32, f32)>,
        last_sample: (f32, f32),
        missing: usize,
    ) {
        let fade_len = missing.min(32);
        if fade_len > 0 && (last_sample.0.abs() > 1e-6 || last_sample.1.abs() > 1e-6) {
            for i in 1..=fade_len {
                let gain = 1.0 - (i as f32 / fade_len as f32);
                queue.push_back((last_sample.0 * gain, last_sample.1 * gain));
            }
        } else {
            for _ in 0..fade_len {
                queue.push_back((0.0, 0.0));
            }
        }
        for _ in fade_len..missing {
            queue.push_back((0.0, 0.0));
        }
    }

    pub(crate) fn pop_dynamic_stem_chunks(&mut self) -> (bool, Vec<DynamicStemChunk>) {
        let now = Instant::now();
        let mut chunks = Vec::with_capacity(self.stems.len());
        for st in &mut self.stems {
            if st.queue.len() < 1024 {
                let missing = 1024 - st.queue.len();
                let gap_ms = now.duration_since(st.last_packet_instant).as_millis() as u64;
                st.underrun_count = st.underrun_count.saturating_add(1);
                Self::fill_underrun_fade_silence(&mut st.queue, st.last_sample, missing);
                st.last_sample = (0.0, 0.0);
                if st.id == "game"
                    && gap_ms >= STEM_REAL_WASAPI_GAP_MS
                    && now.duration_since(st.last_audible) < Duration::from_secs(2)
                    && st.underrun_count % 256 == 1
                {
                    crate::recorder::diag::log_line(
                        "AUDIO_STEMS_WARN",
                        &format!(
                            "stem={} pid={} exe={} wasapi_gap_ms={gap_ms} gap_fill_frames={missing} underruns={}",
                            st.id, st.root_pid, st.executable, st.underrun_count
                        ),
                    );
                }
            }

            let mut chunk_frames = Vec::with_capacity(1024);
            let mut has_energy = false;
            while chunk_frames.len() < 1024 {
                let Some(frame) = st.queue.pop_front() else {
                    break;
                };
                st.last_sample = frame;
                if frame.0.abs() > 1e-5 || frame.1.abs() > 1e-5 {
                    has_energy = true;
                }
                chunk_frames.push(frame);
            }
            if has_energy {
                st.silent_chunk_streak = 0;
            } else {
                st.silent_chunk_streak = st.silent_chunk_streak.saturating_add(1);
                if st.id == "game"
                    && st.silent_chunk_streak == 250
                    && now.duration_since(st.last_audible) < Duration::from_secs(2)
                {
                    crate::recorder::diag::log_line(
                        "AUDIO_STEMS_WARN",
                        &format!(
                            "silent_stem_detected stem={} pid={} exe={} streak_chunks={}",
                            st.id, st.root_pid, st.executable, st.silent_chunk_streak
                        ),
                    );
                }
            }

            chunks.push(DynamicStemChunk {
                id: st.id.clone(),
                name: st.display_name.clone(),
                exe: st.executable.clone(),
                icon_path: st.icon_path.clone(),
                frames: chunk_frames,
            });
        }

        (!chunks.is_empty(), chunks)
    }

    pub fn poll_and_read_dynamic_stems(
        &mut self,
        active_pid_filter: Option<u32>,
        active_game_name: Option<&str>,
    ) -> (bool, Vec<DynamicStemChunk>) {
        self.poll_dynamic_stems(active_pid_filter, active_game_name);
        self.pop_dynamic_stem_chunks()
    }

    #[allow(clippy::type_complexity)]
    pub fn read_isolated_stem_frames(
        &mut self,
        active_pid_filter: Option<u32>,
        active_game_name: Option<&str>,
    ) -> (bool, Vec<(f32, f32)>, Vec<(f32, f32)>, Vec<(f32, f32)>) {
        let (has_stems, chunks) =
            self.poll_and_read_dynamic_stems(active_pid_filter, active_game_name);
        if !has_stems || chunks.is_empty() {
            return (false, Vec::new(), Vec::new(), Vec::new());
        }
        let mut game = Vec::new();
        let mut discord = Vec::new();
        let mut other = Vec::new();
        for c in chunks {
            if c.id == "game" {
                game = c.frames;
            } else if c.id == "discord" {
                discord = c.frames;
            } else if other.is_empty() {
                other = c.frames;
            } else {
                for (i, (l, r)) in c.frames.into_iter().enumerate() {
                    if let Some(target) = other.get_mut(i) {
                        target.0 = soft_limit_sample(target.0 + l);
                        target.1 = soft_limit_sample(target.1 + r);
                    }
                }
            }
        }
        (true, game, discord, other)
    }

    pub fn active_clip_stems(&self) -> Vec<crate::clips::metadata::ClipStemSidecarEntry> {
        self.stems
            .iter()
            .map(|s| crate::clips::metadata::ClipStemSidecarEntry {
                id: s.id.clone(),
                executable: s.executable.clone(),
                display_name: s.display_name.clone(),
                icon_path: s.icon_path.clone(),
            })
            .collect()
    }

    pub fn current_memory_usage_bytes(&self) -> usize {
        let mut total = 0;
        for s in &self.stems {
            total += s.queue.capacity() * std::mem::size_of::<(f32, f32)>();
            total += std::mem::size_of::<DynamicAppStemCapture>();
        }
        total
    }

    pub fn sample_stem_weights(
        &mut self,
        active_pid_filter: Option<u32>,
        active_game_name: Option<&str>,
    ) -> (f32, f32, f32) {
        if self.last_refresh.elapsed() >= STEM_SESSION_REFRESH_INTERVAL {
            self.last_refresh = Instant::now();
            self.refresh_sessions();
        }

        let mut game_peak = 0.0f32;
        let mut discord_peak = 0.0f32;
        let mut other_peak = 0.0f32;

        unsafe {
            for (pid, exe, meter, _) in &self.cached_meters {
                if let Ok(peak) = meter.GetPeakValue() {
                    if peak.is_finite() && peak > 0.0005 {
                        let ctx = crate::recorder::capture::classify_executable_context(
                            exe,
                            *pid,
                            active_pid_filter,
                            active_game_name,
                        );
                        match ctx {
                            crate::recorder::buffer::CaptureContext::Game => {
                                if peak > game_peak {
                                    game_peak = peak;
                                }
                            }
                            crate::recorder::buffer::CaptureContext::Social => {
                                if peak > discord_peak {
                                    discord_peak = peak;
                                }
                            }
                            _ => {
                                if peak > other_peak {
                                    other_peak = peak;
                                }
                            }
                        }
                    }
                }
            }
        }

        let is_game_running =
            active_pid_filter.unwrap_or(0) != 0 || active_game_name.is_some();
        let tg = if game_peak > 0.0005 || is_game_running {
            1.0f32
        } else {
            0.0f32
        };
        let td = if discord_peak > 0.0005 {
            (discord_peak / (game_peak + discord_peak).max(0.001)).clamp(0.15, 1.0)
        } else {
            0.0f32
        };
        let to = if other_peak > 0.0005 {
            (other_peak / (game_peak + other_peak).max(0.001)).clamp(0.15, 1.0)
        } else if !is_game_running {
            1.0f32
        } else {
            0.0f32
        };

        self.smooth_game = self.smooth_game * 0.70 + tg * 0.30;
        self.smooth_discord = self.smooth_discord * 0.70 + td * 0.30;
        self.smooth_other = self.smooth_other * 0.70 + to * 0.30;

        let wg = self.smooth_game.clamp(0.0, 1.0);
        let wd = self.smooth_discord.clamp(0.0, 1.0);
        let wo = self.smooth_other.clamp(0.0, 1.0);
        let total_w = wg + wd + wo;
        if total_w > 1.0 {
            let inv = 1.0 / total_w;
            (wg * inv, wd * inv, wo * inv)
        } else {
            (wg, wd, wo)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_underrun_fade_silence_ramps_smoothly_to_zero() {
        let mut q = VecDeque::new();
        AudioSessionSeparator::fill_underrun_fade_silence(&mut q, (0.8, -0.4), 1024);
        assert_eq!(q.len(), 1024);
        assert!(q[0].0 < 0.8 && q[0].0 > 0.7);
        assert!(q[30].0.abs() < 0.05);
        assert_eq!(q[31], (0.0, 0.0));
        assert_eq!(q[1023], (0.0, 0.0));
    }

    #[test]
    fn test_comms_stem_never_stalls_has_ready_stem_chunk() {
        let mut sep = AudioSessionSeparator::new();
        sep.stems.push(DynamicAppStemCapture {
            id: "discord".to_string(),
            root_pid: 9076,
            executable: "discord.exe".to_string(),
            display_name: "Discord".to_string(),
            icon_path: None,
            captures: Vec::new(),
            activated_at: Instant::now(),
            queue: VecDeque::new(),
            last_sample: (0.0, 0.0),
            last_audible: Instant::now(),
            last_packet_instant: Instant::now(),
            underrun_count: 0,
            silent_chunk_streak: 0,
        });
        assert!(sep.has_ready_stem_chunk(1024, 1024));
        let (ok, chunks) = sep.pop_dynamic_stem_chunks();
        assert!(ok);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].frames.len(), 1024);
    }
}