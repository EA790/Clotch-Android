#![allow(dead_code, unused_imports)]
use std::collections::{HashMap, HashSet};
use std::io::{self, SeekFrom};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use async_trait::async_trait;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{interval, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use crate::core::{LocalLauncherIdentity, persist_cached_launcher_identity};
use crate::tracker::event_bus::{
    now_ms, pause, Confidence, Event, EventReader, EventSink, EventSource, Registration,
    SourceError, MAX_BUFFER, MAX_HTTP_BODY, MAX_LINE_LEN,
};
use crate::games::definitions::*;
use crate::games::detection::*;
use crate::games::event_mapping::*;
use super::*;


#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct RoiMetrics {
    pub center_luma: f32,
    pub border_luma: f32,
    pub border_bright_ratio: f32,
    pub edge_density: f32,
    pub red_hit_arms: u8,
    pub gold_teal_ratio: f32,
}

struct SharedNv12HudCache {
    updated_at: Option<Instant>,
    frame_pts_ms: u64,
    entries: [(f32, f32, RoiMetrics); 12],
}

static SHARED_NV12_HUD_CACHE: std::sync::OnceLock<Mutex<SharedNv12HudCache>> =
    std::sync::OnceLock::new();

const HUD_ROI_COORDS: [(f32, f32); 12] = [
    (0.50, 0.812),
    (0.50, 0.215),
    (0.50, 0.175),
    (0.50, 0.635),
    (0.50, 0.620),
    (0.50, 0.745),
    (0.50, 0.255),
    (0.50, 0.785),
    (0.50, 0.765),
    (0.50, 0.720),
    (0.50, 0.145),
    (0.50, 0.840),
];

pub fn publish_nv12_hud_sample(nv12: &[u8], width: u32, height: u32) -> bool {
    publish_nv12_hud_sample_strided(nv12, width, height, width as usize)
}

static ACTIVE_HUD_COORDS: OnceLock<Mutex<Vec<(f32, f32)>>> = OnceLock::new();

pub fn set_active_hud_coords(coords: &[(f32, f32)]) {
    let slice_len = coords.len().min(12);
    let mtx = ACTIVE_HUD_COORDS.get_or_init(|| Mutex::new(Vec::with_capacity(12)));
    if let Ok(mut g) = mtx.try_lock() {
        if g.as_slice() == &coords[..slice_len] {
            return;
        }
        g.clear();
        g.extend_from_slice(&coords[..slice_len]);
    }
}

pub fn publish_nv12_hud_sample_strided(
    nv12: &[u8],
    width: u32,
    height: u32,
    row_pitch: usize,
) -> bool {
    let fallback_pts_ms = crate::recorder::engine::telemetry::MasterClock::global().now_recorder_ms();
    publish_nv12_hud_sample_strided_at(nv12, width, height, row_pitch, fallback_pts_ms)
}

pub fn publish_nv12_hud_sample_strided_at(
    nv12: &[u8],
    width: u32,
    height: u32,
    row_pitch: usize,
    frame_pts_ms: u64,
) -> bool {
    let w = width as usize;
    let h = height as usize;
    let pitch = row_pitch.max(w);
    let y_bytes = pitch.saturating_mul(h);
    let uv_bytes = pitch.saturating_mul(h / 2);
    let expected_len = y_bytes.saturating_add(uv_bytes);
    if w < 320 || h < 240 || w % 2 != 0 || h % 2 != 0 || nv12.len() < expected_len {
        return false;
    }
    let y_plane = &nv12[..y_bytes];
    let uv_plane = &nv12[y_bytes..expected_len];

    let mut coords_buf = [(0.0f32, 0.0f32); 12];
    let mut coords_len = 0usize;
    if let Some(mtx) = ACTIVE_HUD_COORDS.get() {
        if let Ok(g) = mtx.try_lock() {
            coords_len = g.len().min(12);
            coords_buf[..coords_len].copy_from_slice(&g[..coords_len]);
        }
    }

    let active_slice = if coords_len > 0 {
        &coords_buf[..coords_len]
    } else {
        &HUD_ROI_COORDS[..]
    };

    let mut next_entries = [(0.0f32, 0.0f32, RoiMetrics::default()); 12];
    for (idx, &(cx, cy)) in active_slice.iter().enumerate() {
        let m = compute_roi_metrics_nv12_strided(y_plane, uv_plane, w, h, pitch, cx, cy);
        next_entries[idx] = (cx, cy, m);
    }

    let mtx = SHARED_NV12_HUD_CACHE.get_or_init(|| {
        Mutex::new(SharedNv12HudCache {
            updated_at: None,
            frame_pts_ms: 0,
            entries: [(0.0, 0.0, RoiMetrics::default()); 12],
        })
    });
    if let Ok(mut guard) = mtx.try_lock() {
        guard.updated_at = Some(Instant::now());
        guard.frame_pts_ms = frame_pts_ms;
        guard.entries = next_entries;
        true
    } else {
        false
    }
}

pub fn invalidate_shared_nv12_hud_cache() {
    if let Some(mtx) = SHARED_NV12_HUD_CACHE.get() {
        if let Ok(mut guard) = mtx.try_lock() {
            guard.updated_at = None;
            guard.frame_pts_ms = 0;
        }
    }
}

pub fn read_shared_nv12_hud_metrics(norm_cx: f32, norm_cy: f32) -> Option<RoiMetrics> {
    read_shared_nv12_hud_metrics_with_pts(norm_cx, norm_cy).map(|(m, _)| m)
}

pub fn read_shared_nv12_hud_metrics_with_pts(
    norm_cx: f32,
    norm_cy: f32,
) -> Option<(RoiMetrics, u64)> {
    let mtx = SHARED_NV12_HUD_CACHE.get()?;
    let guard = mtx.lock().ok()?;
    let updated = guard.updated_at?;
    if updated.elapsed() > Duration::from_millis(2_500) {
        return None;
    }
    let pts_ms = guard.frame_pts_ms;
    for &(cx, cy, metrics) in &guard.entries {
        if (cx - norm_cx).abs() < 0.005 && (cy - norm_cy).abs() < 0.005 {
            if metrics.center_luma < 1.0 && metrics.border_luma < 1.0 {
                return None;
            }
            return Some((metrics, pts_ms));
        }
    }
    None
}

fn compute_roi_metrics_nv12(
    y_plane: &[u8],
    uv_plane: &[u8],
    w: usize,
    h: usize,
    norm_cx: f32,
    norm_cy: f32,
) -> RoiMetrics {
    compute_roi_metrics_nv12_strided(y_plane, uv_plane, w, h, w, norm_cx, norm_cy)
}

fn compute_roi_metrics_nv12_strided(
    y_plane: &[u8],
    uv_plane: &[u8],
    w: usize,
    h: usize,
    row_pitch: usize,
    norm_cx: f32,
    norm_cy: f32,
) -> RoiMetrics {
    let side: usize = 36;
    let (roi_x, roi_y, roi_w, roi_h) = if crate::games::hud_geometry::is_hud_geometry_resolver_enabled() {
        let profile = crate::games::hud_geometry::RoiProfile::from_normalized_16x9(
            norm_cx,
            norm_cy,
            side as f32,
            crate::games::hud_geometry::HudScaleMode::SafeArea16x9Centered,
        );
        let frame = crate::games::hud_geometry::FrameSize::new(w as u32, h as u32);
        let Some(rect) = crate::games::hud_geometry::resolve_roi_cached(
            &profile,
            frame,
            profile.scale_mode,
            1.0,
        ) else {
            return RoiMetrics::default();
        };
        (rect.x as i32, rect.y as i32, rect.width as i32, rect.height as i32)
    } else {
        let wf = w as f32;
        let hf = h as f32;
        let target_aspect = 16.0f32 / 9.0f32;
        let cur_aspect = wf / hf.max(1.0);
        let (hud_x, hud_y, hud_w, hud_h) = if cur_aspect > target_aspect * 1.05 {
            let inner_w = hf * target_aspect;
            ((wf - inner_w) * 0.5, 0.0, inner_w, hf)
        } else {
            (0.0, 0.0, wf, hf)
        };
        let cx_px = (hud_x + hud_w * norm_cx) as i32;
        let cy_px = (hud_y + hud_h * norm_cy) as i32;
        let scale_num = (h as i32).max(360);
        let span = ((side as i32) * scale_num) / 1080;
        (cx_px - span / 2, cy_px - span / 2, span.max(1), span.max(1))
    };

    let mut center_luma_sum = 0.0f32;
    let mut center_count = 0u32;
    let mut border_luma_sum = 0.0f32;
    let mut border_bright = 0u32;
    let mut border_count = 0u32;
    let mut edge_hits = 0u32;
    let mut edge_total = 0u32;
    let mut gold_teal = 0u32;
    let mut arm_red = [0u32; 4];

    let c_min = side / 4;
    let c_max = (side * 3) / 4;

    for gy in 0..side {
        let py = (roi_y + (gy as i32 * roi_h) / side as i32).clamp(0, h as i32 - 2) as usize;
        let py_next = (py + 1).min(h - 1);
        let pitch = row_pitch.max(w);
        let y_row = py * pitch;
        let y_row_next = py_next * pitch;
        let uv_row = (py / 2) * pitch;

        for gx in 0..side {
            let px = (roi_x + (gx as i32 * roi_w) / side as i32).clamp(0, w as i32 - 2) as usize;
            let px_next = (px + 1).min(w - 1);

            let luma = y_plane[y_row + px] as f32;
            let uv_idx = uv_row + (px & !1);
            let u = uv_plane[uv_idx] as f32 - 128.0;
            let v = uv_plane[uv_idx + 1] as f32 - 128.0;
            let r = (luma + 1.402 * v).clamp(0.0, 255.0);
            let g = (luma - 0.344136 * u - 0.714136 * v).clamp(0.0, 255.0);
            let b = (luma + 1.772 * u).clamp(0.0, 255.0);

            let in_center = gx >= c_min && gx < c_max && gy >= c_min && gy < c_max;
            if in_center {
                center_luma_sum += luma;
                center_count += 1;
                if (r > 180.0 && g > 140.0 && b < 110.0) || (b > 170.0 && g > 170.0 && r < 120.0) {
                    gold_teal += 1;
                }
                if gx + 1 < c_max && gy + 1 < c_max {
                    let luma_r = y_plane[y_row + px_next] as f32;
                    let luma_d = y_plane[y_row_next + px] as f32;
                    let grad = (luma - luma_r).abs() + (luma - luma_d).abs();
                    edge_total += 1;
                    if grad > 42.0 {
                        edge_hits += 1;
                    }
                }
            } else if gx < 4 || gx >= side - 4 || gy < 4 || gy >= side - 4 {
                border_luma_sum += luma;
                border_count += 1;
                if luma > 210.0 {
                    border_bright += 1;
                }
            }

            if r > 195.0 && g < 75.0 && b < 75.0 && (r - g) > 125.0 {
                if gx >= 6 && gx <= 14 && gy >= 6 && gy <= 14 {
                    arm_red[0] += 1;
                } else if gx >= side - 15 && gx <= side - 7 && gy >= 6 && gy <= 14 {
                    arm_red[1] += 1;
                } else if gx >= 6 && gx <= 14 && gy >= side - 15 && gy <= side - 7 {
                    arm_red[2] += 1;
                } else if gx >= side - 15 && gx <= side - 7 && gy >= side - 15 && gy <= side - 7 {
                    arm_red[3] += 1;
                }
            }
        }
    }

    let active_arms = arm_red.iter().filter(|&&c| c >= 3).count() as u8;

    RoiMetrics {
        center_luma: if center_count > 0 {
            center_luma_sum / (center_count as f32)
        } else {
            0.0
        },
        border_luma: if border_count > 0 {
            border_luma_sum / (border_count as f32)
        } else {
            0.0
        },
        border_bright_ratio: if border_count > 0 {
            (border_bright as f32) / (border_count as f32)
        } else {
            0.0
        },
        edge_density: if edge_total > 0 {
            (edge_hits as f32) / (edge_total as f32)
        } else {
            0.0
        },
        red_hit_arms: active_arms,
        gold_teal_ratio: if center_count > 0 {
            (gold_teal as f32) / (center_count as f32)
        } else {
            0.0
        },
    }
}

#[cfg(windows)]
pub(crate) struct TinyRoiSampler {
    last_hwnd: usize,
    last_allowed: bool,
}

#[cfg(windows)]
unsafe impl Send for TinyRoiSampler {}

#[cfg(windows)]
impl TinyRoiSampler {
    pub(crate) fn new(_side: i32) -> Option<Self> {
        Some(Self {
            last_hwnd: 0,
            last_allowed: false,
        })
    }

    fn is_foreground_game(&mut self, allowed_procs: &[&str]) -> bool {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
            PROCESS_QUERY_LIMITED_INFORMATION,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
        };

        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() || IsIconic(hwnd).as_bool() {
                return false;
            }
            let raw_hwnd = hwnd.0 as usize;
            if raw_hwnd != self.last_hwnd {
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                let mut matched = false;
                if pid != 0 && pid != std::process::id() {
                    let mut exe_opt: Option<String> = None;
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
                            exe_opt = Path::new(&path_str)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .map(|s| s.to_lowercase());
                        }
                    }
                    if exe_opt.is_none() {
                        #[repr(C)]
                        struct ProcEntry32W {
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
                        extern "system" {
                            fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> isize;
                            fn Process32FirstW(h_snapshot: isize, lppe: *mut ProcEntry32W) -> i32;
                            fn Process32NextW(h_snapshot: isize, lppe: *mut ProcEntry32W) -> i32;
                        }
                        let snap = CreateToolhelp32Snapshot(0x00000002, 0);
                        if snap != -1 && snap != 0 {
                            let mut entry: ProcEntry32W = std::mem::zeroed();
                            entry.dw_size = std::mem::size_of::<ProcEntry32W>() as u32;
                            if Process32FirstW(snap, &mut entry) != 0 {
                                loop {
                                    if entry.th32_process_id == pid {
                                        let end = entry
                                            .sz_exe_file
                                            .iter()
                                            .position(|&c| c == 0)
                                            .unwrap_or(entry.sz_exe_file.len());
                                        let name = String::from_utf16_lossy(&entry.sz_exe_file[..end])
                                            .to_lowercase();
                                        if !name.is_empty() {
                                            exe_opt = Some(name);
                                        }
                                        break;
                                    }
                                    if Process32NextW(snap, &mut entry) == 0 {
                                        break;
                                    }
                                }
                            }
                            let _ = CloseHandle(windows::Win32::Foundation::HANDLE(
                                snap as *mut std::ffi::c_void,
                            ));
                        }
                    }
                    if let Some(exe_name) = exe_opt {
                        let exe_stem = exe_name.trim_end_matches(".exe");
                        matched = allowed_procs.iter().any(|p| {
                            let p_low = p.trim().to_lowercase();
                            let stem = p_low.trim_end_matches(".exe");
                            exe_name == p_low || (!stem.is_empty() && exe_stem == stem)
                        });
                    }
                }
                self.last_hwnd = raw_hwnd;
                self.last_allowed = matched;
            }
            self.last_allowed
        }
    }

    fn sample_foreground(
        &mut self,
        allowed_procs: &[&str],
        norm_cx: f32,
        norm_cy: f32,
    ) -> Option<RoiMetrics> {
        if !self.is_foreground_game(allowed_procs) {
            return None;
        }
        crate::tracker::touch_hud_sampling_heartbeat();
        read_shared_nv12_hud_metrics(norm_cx, norm_cy)
    }
}

pub(crate) fn valorant_hud_confirm_ticks(
    in_match: bool,
    died_in_round: bool,
    is_respawn_mode: bool,
    in_soft_quiet_window: bool,
    presence_connected: bool,
) -> u32 {
    if (presence_connected && !in_match)
        || (died_in_round && !is_respawn_mode)
        || in_soft_quiet_window
    {
        3
    } else {
        2
    }
}

pub(crate) fn generic_hud_confirm_ticks(suppressed_hint: bool) -> u32 {
    if suppressed_hint {
        3
    } else {
        2
    }
}

pub(crate) async fn run_valorant_hud_loop(
    sink: EventSink,
    tracker: Arc<Mutex<ValorantTracker>>,
    presence_connected: Arc<std::sync::atomic::AtomicBool>,
    log_active: Arc<std::sync::atomic::AtomicBool>,
    cancel: CancellationToken,
) {
    #[cfg(windows)]
    {
        let Some(mut sampler) = TinyRoiSampler::new(36) else {
            return;
        };
        let procs = ["valorant-win64-shipping.exe", "valorant.exe"];
        let mut ema_luma = 0.0f32;
        let mut ema_edge = 0.0f32;
        let mut initialized = false;
        let mut ctrl_ema_luma = 0.0f32;
        let mut ctrl_ema_edge = 0.0f32;
        let mut ctrl_initialized = false;
        let mut right_ema_luma = 0.0f32;
        let mut right_initialized = false;
        let mut header_ema_luma = 0.0f32;
        let mut header_initialized = false;
        let mut banner_active = false;
        let mut active_ticks = 0u32;
        let mut cooldown_until: Option<Instant> = None;
        let mut menu_cooldown_until: Option<Instant> = None;
        let mut pending_first_trigger_pts_ms: Option<u64> = None;

        loop {
            let pressure_tier = crate::recorder::recorder_pressure_tier();
            let eff_hz = crate::recorder::effective_hud_hz(8, pressure_tier).max(4);
            let tick_ms = (1000u64 / eff_hz as u64).max(1);
            let sleep_fut = tokio::time::sleep(Duration::from_millis(tick_ms));
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = sleep_fut => {}
            }

            if !crate::tracker::is_experimental_hud_pixel_enabled() {
                crate::recorder::engine::diag::log_event_suppression_throttled(
                    "val_hud_disabled",
                    5_000,
                    "valorant",
                    "player.kill",
                    "valorant_hud",
                    "hud_suppressed",
                    &crate::tracker::current_live_phase(),
                    "detail=experimental_hud_pixel_disabled",
                );
                banner_active = false;
                active_ticks = 0;
                initialized = false;
                ctrl_initialized = false;
                continue;
            }

            let _ = &log_active;
            let now_loop = Instant::now();
            let (in_match, died_in_round, current_mode, in_soft_quiet) = tracker
                .lock()
                .map(|t| {
                    (
                        t.combat.in_match,
                        t.combat.died_in_round,
                        t.combat.current_mode.clone(),
                        t.combat.in_soft_quiet_window(now_loop),
                    )
                })
                .unwrap_or((false, false, String::new(), false));
            let is_respawn_mode = current_mode.eq_ignore_ascii_case("Deathmatch")
                || current_mode.eq_ignore_ascii_case("Team Deathmatch")
                || current_mode.eq_ignore_ascii_case("Shooting Range")
                || current_mode.eq_ignore_ascii_case("Escalation");
            let pres_conn = presence_connected.load(std::sync::atomic::Ordering::Acquire);
            let required_ticks = valorant_hud_confirm_ticks(
                in_match,
                died_in_round,
                is_respawn_mode,
                in_soft_quiet,
                pres_conn,
            );

            set_active_hud_coords(&[
                (0.50, 0.812),
                (0.35, 0.812),
                (0.65, 0.812),
                (0.50, 0.215),
            ]);
            let Some(m) = sampler.sample_foreground(&procs, 0.50, 0.812) else {
                banner_active = false;
                active_ticks = 0;
                pending_first_trigger_pts_ms = None;
                initialized = false;
                ctrl_initialized = false;
                right_initialized = false;
                header_initialized = false;
                continue;
            };
            let current_pts_ms = read_shared_nv12_hud_metrics_with_pts(0.50, 0.812)
                .map(|(_, p)| p)
                .filter(|&p| p > 0)
                .unwrap_or_else(|| {
                    crate::recorder::engine::telemetry::MasterClock::global().now_recorder_ms()
                });

            let left_ui_shift = if let Some(cm) = read_shared_nv12_hud_metrics(0.35, 0.812) {
                if !ctrl_initialized {
                    ctrl_ema_luma = cm.center_luma;
                    ctrl_ema_edge = cm.edge_density;
                    ctrl_initialized = true;
                    false
                } else {
                    let shift = (cm.center_luma - ctrl_ema_luma).abs() > 16.0
                        || (cm.edge_density - ctrl_ema_edge).abs() > 0.055;
                    ctrl_ema_luma = ctrl_ema_luma * 0.90 + cm.center_luma * 0.10;
                    ctrl_ema_edge = ctrl_ema_edge * 0.90 + cm.edge_density * 0.10;
                    shift
                }
            } else {
                false
            };
            let right_ui_shift = if let Some(rm) = read_shared_nv12_hud_metrics(0.65, 0.812) {
                if !right_initialized {
                    right_ema_luma = rm.center_luma;
                    right_initialized = true;
                    false
                } else {
                    let shift = (rm.center_luma - right_ema_luma).abs() > 18.0;
                    right_ema_luma = right_ema_luma * 0.90 + rm.center_luma * 0.10;
                    shift
                }
            } else {
                false
            };
            let header_ui_shift = if let Some(hm) = read_shared_nv12_hud_metrics(0.50, 0.215) {
                if !header_initialized {
                    header_ema_luma = hm.center_luma;
                    header_initialized = true;
                    false
                } else {
                    let shift = (hm.center_luma - header_ema_luma).abs() > 22.0;
                    header_ema_luma = header_ema_luma * 0.90 + hm.center_luma * 0.10;
                    shift
                }
            } else {
                false
            };
            let wide_flash = left_ui_shift || right_ui_shift || header_ui_shift;
            if wide_flash {
                menu_cooldown_until = Some(Instant::now() + Duration::from_millis(1000));
            }

            if wide_flash || m.red_hit_arms >= 3 || m.border_bright_ratio > 0.48 || m.border_luma > 180.0 {
                banner_active = false;
                active_ticks = 0;
                pending_first_trigger_pts_ms = None;
                if m.border_bright_ratio > 0.48 || m.border_luma > 180.0 || wide_flash {
                    initialized = false;
                }
                continue;
            }

            if !initialized {
                ema_luma = m.center_luma;
                ema_edge = m.edge_density;
                initialized = true;
                continue;
            }

            let contrast = m.center_luma - m.border_luma;
            let luma_rise = m.center_luma - ema_luma;
            let edge_rise = m.edge_density - ema_edge;
            let clean_bg = m.border_bright_ratio <= 0.44 && m.border_luma <= 172.0;
            let cooldown_filter_on = crate::tracker::is_cooldown_filter_enabled();
            let menu_ok = !cooldown_filter_on || menu_cooldown_until.map_or(true, |until| Instant::now() >= until);

            let emblem_present = clean_bg
                && !wide_flash
                && menu_ok
                && contrast > 26.0
                && m.edge_density > 0.15
                && (luma_rise > 15.0 || edge_rise > 0.048)
                && (m.gold_teal_ratio >= 0.015 || contrast > 34.0)
                && m.red_hit_arms < 3;

            if emblem_present {
                active_ticks += 1;
                if active_ticks == 1 {
                    pending_first_trigger_pts_ms = Some(current_pts_ms);
                }
                let now = Instant::now();
                let cooldown_ok = !cooldown_filter_on || cooldown_until.map_or(true, |until| now >= until);
                if !banner_active && active_ticks >= required_ticks && cooldown_ok {
                    banner_active = true;
                    cooldown_until = Some(now + Duration::from_millis(2200));
                    let first_pts = pending_first_trigger_pts_ms.unwrap_or(current_pts_ms);
                    pending_first_trigger_pts_ms = None;
                    let events = {
                        let mut t = match tracker.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        t.combat.record_kill(false, "hud_banner", now)
                    };
                    for mut ev in events {
                        if let Some(obj) = ev.data.as_object_mut() {
                            obj.insert("occurred_at_ms".into(), json!(first_pts));
                            obj.insert("first_frame_pts_ms".into(), json!(first_pts));
                            obj.insert("pts_is_capture_time".into(), json!(true));
                            obj.insert("latency_compensated".into(), json!(true));
                        }
                        sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
                    }
                } else if !banner_active && active_ticks >= required_ticks && !cooldown_ok {
                    if crate::recorder::engine::diag::should_emit_diag() {
                        crate::recorder::engine::diag::log_event_suppression_throttled(
                            "val_hud_cooldown",
                            2_000,
                            "valorant",
                            "player.kill",
                            "valorant_hud",
                            "cooldown",
                            &crate::tracker::current_live_phase(),
                            &format!("active_ticks={active_ticks}"),
                        );
                    }
                } else if active_ticks > 20 {
                    ema_luma = ema_luma * 0.85 + m.center_luma * 0.15;
                    ema_edge = ema_edge * 0.85 + m.edge_density * 0.15;
                }
            } else {
                banner_active = false;
                active_ticks = 0;
                pending_first_trigger_pts_ms = None;
                ema_luma = ema_luma * 0.90 + m.center_luma * 0.10;
                ema_edge = ema_edge * 0.90 + m.edge_density * 0.10;
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (sink, tracker, presence_connected, log_active);
        cancel.cancelled().await;
    }
}

pub(crate) async fn run_hud_highlight_loop(
    sink: EventSink,
    cancel: CancellationToken,
    profile: HudGameProfile,
    allowed_procs: &[&str],
) {
    run_hud_highlight_loop_with_suppression(sink, cancel, profile, allowed_procs, None).await;
}

pub(crate) async fn run_hud_highlight_loop_with_suppression(
    sink: EventSink,
    cancel: CancellationToken,
    profile: HudGameProfile,
    allowed_procs: &[&str],
    suppressed: Option<Arc<std::sync::atomic::AtomicBool>>,
) {
    #[cfg(windows)]
    {
        let Some(mut sampler) = TinyRoiSampler::new(36) else {
            return;
        };
        let mut combat = CombatHighlightTracker::for_game(sink.game());

        let mut ema_luma = 0.0f32;
        let mut ema_edge = 0.0f32;
        let mut initialized = false;
        let mut ctrl_ema_luma = 0.0f32;
        let mut ctrl_ema_edge = 0.0f32;
        let mut ctrl_initialized = false;
        let mut right_ema_luma = 0.0f32;
        let mut right_initialized = false;
        let mut banner_active = false;
        let mut active_ticks = 0u32;
        let mut cooldown_until: Option<Instant> = None;
        let mut menu_cooldown_until: Option<Instant> = None;
        let mut pending_first_trigger_pts_ms: Option<u64> = None;

        let mut obj_ema_luma = 0.0f32;
        let mut obj_ema_edge = 0.0f32;
        let mut obj_initialized = false;
        let mut obj_banner_active = false;
        let mut obj_active_ticks = 0u32;
        let mut obj_cooldown_until: Option<Instant> = None;
        let mut obj_first_trigger_pts_ms: Option<u64> = None;

        let (primary_cx, primary_cy) = match profile {
            HudGameProfile::Valorant => (0.50, 0.812),
            HudGameProfile::Overwatch2 => (0.50, 0.635),
            HudGameProfile::CallOfDuty => (0.50, 0.620),
            HudGameProfile::Battlefield | HudGameProfile::ArcRaiders => (0.50, 0.745),
            HudGameProfile::RocketLeague => (0.50, 0.255),
            HudGameProfile::ApexLegends | HudGameProfile::TheFinals => (0.50, 0.785),
            HudGameProfile::Fortnite => (0.50, 0.765),
            HudGameProfile::RainbowSixSiege | HudGameProfile::MarvelRivals => (0.50, 0.720),
            HudGameProfile::EaSportsFc => (0.50, 0.145),
            HudGameProfile::EFootball => (0.50, 0.840),
        };
        let has_objective_banner = matches!(
            profile,
            HudGameProfile::Battlefield
                | HudGameProfile::CallOfDuty
                | HudGameProfile::ArcRaiders
                | HudGameProfile::Overwatch2
                | HudGameProfile::TheFinals
        );

        loop {
            let pressure_tier = crate::recorder::recorder_pressure_tier();
            let eff_hz = crate::recorder::effective_hud_hz(8, pressure_tier).max(4);
            let tick_ms = (1000u64 / eff_hz as u64).max(1);
            let sleep_fut = tokio::time::sleep(Duration::from_millis(tick_ms));
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = sleep_fut => {}
            }

            if !crate::tracker::is_experimental_hud_pixel_enabled() {
                crate::recorder::engine::diag::log_event_suppression_throttled(
                    "hud_generic_disabled",
                    5_000,
                    profile.game_key(),
                    "highlight",
                    "hud_sampler",
                    "hud_suppressed",
                    &crate::tracker::current_live_phase(),
                    "detail=experimental_hud_pixel_disabled",
                );
                banner_active = false;
                active_ticks = 0;
                pending_first_trigger_pts_ms = None;
                initialized = false;
                ctrl_initialized = false;
                right_initialized = false;
                obj_banner_active = false;
                obj_active_ticks = 0;
                obj_first_trigger_pts_ms = None;
                continue;
            }
            let suppressed_hint = suppressed
                .as_ref()
                .is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire));
            let required_ticks = generic_hud_confirm_ticks(suppressed_hint);

            let is_sports = matches!(
                profile,
                HudGameProfile::RocketLeague
                    | HudGameProfile::EaSportsFc
                    | HudGameProfile::EFootball
            );
            if has_objective_banner {
                set_active_hud_coords(&[
                    (primary_cx, primary_cy),
                    (0.35, primary_cy),
                    (0.65, primary_cy),
                    (0.50, 0.175),
                ]);
            } else {
                set_active_hud_coords(&[
                    (primary_cx, primary_cy),
                    (0.35, primary_cy),
                    (0.65, primary_cy),
                ]);
            }

            let Some(m) = sampler.sample_foreground(allowed_procs, primary_cx, primary_cy) else {
                banner_active = false;
                active_ticks = 0;
                pending_first_trigger_pts_ms = None;
                initialized = false;
                ctrl_initialized = false;
                right_initialized = false;
                obj_banner_active = false;
                obj_active_ticks = 0;
                obj_first_trigger_pts_ms = None;
                obj_initialized = false;
                continue;
            };
            let current_pts_ms = read_shared_nv12_hud_metrics_with_pts(primary_cx, primary_cy)
                .map(|(_, p)| p)
                .filter(|&p| p > 0)
                .unwrap_or_else(|| {
                    crate::recorder::engine::telemetry::MasterClock::global().now_recorder_ms()
                });

            let left_ui_shift = if let Some(cm) = read_shared_nv12_hud_metrics(0.35, primary_cy) {
                if !ctrl_initialized {
                    ctrl_ema_luma = cm.center_luma;
                    ctrl_ema_edge = cm.edge_density;
                    ctrl_initialized = true;
                    false
                } else {
                    let shift = (cm.center_luma - ctrl_ema_luma).abs() > 18.0
                        || (cm.edge_density - ctrl_ema_edge).abs() > 0.055;
                    ctrl_ema_luma = ctrl_ema_luma * 0.88 + cm.center_luma * 0.12;
                    ctrl_ema_edge = ctrl_ema_edge * 0.88 + cm.edge_density * 0.12;
                    shift
                }
            } else {
                false
            };
            let right_ui_shift = if let Some(rm) = read_shared_nv12_hud_metrics(0.65, primary_cy) {
                if !right_initialized {
                    right_ema_luma = rm.center_luma;
                    right_initialized = true;
                    false
                } else {
                    let shift = (rm.center_luma - right_ema_luma).abs() > 20.0;
                    right_ema_luma = right_ema_luma * 0.88 + rm.center_luma * 0.12;
                    shift
                }
            } else {
                false
            };
            let wide_flash = if is_sports {
                false
            } else {
                left_ui_shift || right_ui_shift
            };
            if wide_flash {
                menu_cooldown_until = Some(Instant::now() + Duration::from_millis(1000));
            }

            if wide_flash || (!is_sports && m.red_hit_arms >= 3) || m.border_bright_ratio > 0.54 || m.border_luma > 188.0 {
                banner_active = false;
                active_ticks = 0;
                pending_first_trigger_pts_ms = None;
                if m.border_bright_ratio > 0.54 || m.border_luma > 188.0 || wide_flash {
                    initialized = false;
                }
            } else if !initialized {
                ema_luma = m.center_luma;
                ema_edge = m.edge_density;
                initialized = true;
            } else {
                let contrast = m.center_luma - m.border_luma;
                let luma_rise = m.center_luma - ema_luma;
                let edge_rise = m.edge_density - ema_edge;

                let clean_bg = m.border_bright_ratio <= 0.46 && m.border_luma <= 174.0;
                let cooldown_filter_on = crate::tracker::is_cooldown_filter_enabled();
                let menu_ok = !cooldown_filter_on
                    || is_sports
                    || menu_cooldown_until.map_or(true, |until| Instant::now() >= until);
                let triggered = clean_bg
                    && !wide_flash
                    && menu_ok
                    && contrast > 26.0
                    && m.edge_density > 0.15
                    && (luma_rise > 16.0 || edge_rise > 0.048)
                    && (is_sports || m.red_hit_arms < 3);

                let cooldown_ms = if is_sports { 14_000u64 } else { 2_000u64 };
                if triggered {
                    active_ticks += 1;
                    if active_ticks == 1 {
                        pending_first_trigger_pts_ms = Some(current_pts_ms);
                    }
                    let now = Instant::now();
                    let cooldown_ok =
                        !cooldown_filter_on || cooldown_until.map_or(true, |until| now >= until);
                    if !banner_active && active_ticks >= required_ticks && cooldown_ok {
                        banner_active = true;
                        cooldown_until = Some(now + Duration::from_millis(cooldown_ms));
                        let first_pts = pending_first_trigger_pts_ms.unwrap_or(current_pts_ms);
                        pending_first_trigger_pts_ms = None;
                        if is_sports {
                            combat.seq = combat.seq.wrapping_add(1);
                            sink.emit_detailed(
                                "sport.goal",
                                None,
                                Confidence::Inferred,
                                Some(format!("sport_hud_goal:{}", combat.seq)),
                                json!({
                                    "via": "hud_banner",
                                    "by_local": true,
                                    "occurred_at_ms": first_pts,
                                    "first_frame_pts_ms": first_pts,
                                    "pts_is_capture_time": true,
                                    "latency_compensated": true,
                                }),
                            );
                        } else {
                            for mut ev in combat.record_kill(false, "hud_detector", now) {
                                if let Some(obj) = ev.data.as_object_mut() {
                                    obj.insert("occurred_at_ms".into(), json!(first_pts));
                                    obj.insert("first_frame_pts_ms".into(), json!(first_pts));
                                    obj.insert("pts_is_capture_time".into(), json!(true));
                                    obj.insert("latency_compensated".into(), json!(true));
                                }
                                sink.emit_detailed(ev.kind, None, ev.confidence, ev.dedup_key, ev.data);
                            }
                        }
                    } else if !banner_active && active_ticks >= required_ticks && !cooldown_ok {
                        if crate::recorder::engine::diag::should_emit_diag() {
                            crate::recorder::engine::diag::log_event_suppression_throttled(
                                "hud_generic_cooldown",
                                2_000,
                                profile.game_key(),
                                "highlight",
                                "hud_sampler",
                                "cooldown",
                                &crate::tracker::current_live_phase(),
                                &format!("cooldown_ms={cooldown_ms}"),
                            );
                        }
                    } else if active_ticks > 20 {
                        ema_luma = ema_luma * 0.8 + m.center_luma * 0.2;
                        ema_edge = ema_edge * 0.8 + m.edge_density * 0.2;
                    }
                } else {
                    banner_active = false;
                    active_ticks = 0;
                    pending_first_trigger_pts_ms = None;
                    ema_luma = ema_luma * 0.88 + m.center_luma * 0.12;
                    ema_edge = ema_edge * 0.88 + m.edge_density * 0.12;
                }
            }

            if has_objective_banner {
                if let Some(om) = read_shared_nv12_hud_metrics(0.50, 0.175) {
                    if om.border_bright_ratio > 0.52 || om.border_luma > 185.0 {
                        obj_banner_active = false;
                        obj_active_ticks = 0;
                        obj_first_trigger_pts_ms = None;
                    } else if !obj_initialized {
                        obj_ema_luma = om.center_luma;
                        obj_ema_edge = om.edge_density;
                        obj_initialized = true;
                    } else {
                        let o_contrast = om.center_luma - om.border_luma;
                        let o_luma_rise = om.center_luma - obj_ema_luma;
                        let o_edge_rise = om.edge_density - obj_ema_edge;
                        let o_clean_bg =
                            om.border_bright_ratio <= 0.38 && om.border_luma <= 165.0;
                        let o_triggered = o_clean_bg
                            && o_contrast > 34.0
                            && om.edge_density > 0.18
                            && o_luma_rise > 20.0
                            && o_edge_rise > 0.055;
                        if o_triggered {
                            obj_active_ticks += 1;
                            if obj_active_ticks == 1 {
                                obj_first_trigger_pts_ms = Some(current_pts_ms);
                            }
                            let now = Instant::now();
                            let obj_cd_ok = !crate::tracker::is_cooldown_filter_enabled()
                                || obj_cooldown_until.map_or(true, |until| now >= until);
                            if !obj_banner_active && obj_active_ticks >= 4 && obj_cd_ok {
                                obj_banner_active = true;
                                obj_cooldown_until = Some(now + Duration::from_millis(12000));
                                let first_obj_pts =
                                    obj_first_trigger_pts_ms.unwrap_or(current_pts_ms);
                                obj_first_trigger_pts_ms = None;
                                combat.seq = combat.seq.wrapping_add(1);
                                sink.emit_detailed(
                                    "objective.secured",
                                    None,
                                    Confidence::Inferred,
                                    Some(format!("hud_objective:{}", combat.seq)),
                                    json!({
                                        "via": "hud_objective_banner",
                                        "objective": "objective_capture",
                                        "by_local": true,
                                        "occurred_at_ms": first_obj_pts,
                                        "first_frame_pts_ms": first_obj_pts,
                                        "pts_is_capture_time": true,
                                        "latency_compensated": true,
                                    }),
                                );
                            } else if obj_active_ticks > 25 {
                                obj_ema_luma = obj_ema_luma * 0.8 + om.center_luma * 0.2;
                                obj_ema_edge = obj_ema_edge * 0.8 + om.edge_density * 0.2;
                            }
                        } else {
                            obj_banner_active = false;
                            obj_active_ticks = 0;
                            obj_first_trigger_pts_ms = None;
                            obj_ema_luma = obj_ema_luma * 0.88 + om.center_luma * 0.12;
                            obj_ema_edge = obj_ema_edge * 0.88 + om.edge_density * 0.12;
                        }
                    }
                } else {
                    obj_banner_active = false;
                    obj_active_ticks = 0;
                    obj_first_trigger_pts_ms = None;
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (sink, profile, allowed_procs, suppressed);
        cancel.cancelled().await;
    }
}

use crate::games::definitions::HudGameProfile;
use std::cell::Cell;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shared_hud_cache_preserves_frame_pts() {
        let w = 640usize;
        let h = 360usize;
        let nv12 = vec![80u8; w * h + (w * h) / 2];
        assert!(publish_nv12_hud_sample_strided_at(
            &nv12,
            w as u32,
            h as u32,
            w,
            123_456
        ));
        let (m, pts) = read_shared_nv12_hud_metrics_with_pts(0.50, 0.812).expect("fresh cache");
        assert_eq!(pts, 123_456);
        assert!((m.center_luma - 80.0).abs() < 1.0);

        if let Some(mtx) = SHARED_NV12_HUD_CACHE.get() {
            if let Ok(mut guard) = mtx.lock() {
                guard.updated_at = Some(Instant::now() - Duration::from_millis(700));
            }
        }
        assert!(
            read_shared_nv12_hud_metrics_with_pts(0.50, 0.812).is_some(),
            "700ms interval (e.g. under governor load) must not drop valid HUD cache"
        );
    }

    #[test]
    fn test_hud_never_blocked_by_cross_source_states() {
        assert_eq!(valorant_hud_confirm_ticks(true, false, false, false, true), 2);
        assert_eq!(valorant_hud_confirm_ticks(false, false, false, false, true), 3);
        assert_eq!(valorant_hud_confirm_ticks(true, true, false, false, true), 3);
        assert_eq!(valorant_hud_confirm_ticks(true, true, true, false, true), 2);
        assert_eq!(valorant_hud_confirm_ticks(true, false, false, true, true), 3);
        assert_eq!(generic_hud_confirm_ticks(false), 2);
        assert_eq!(generic_hud_confirm_ticks(true), 3);
    }

    #[test]
    fn test_nv12_cache_invalidation_and_aspect_ratio_scaling() {
        let res_list = [(1280u32, 720u32), (1920u32, 1080u32), (2560u32, 1440u32), (3440u32, 1440u32)];
        for (w, h) in res_list {
            let wu = w as usize;
            let hu = h as usize;
            let mut nv12 = vec![40u8; wu * hu + (wu * hu) / 2];
            for y in 0..hu {
                let off = y * wu;
                for x in 0..wu {
                    let _ = off + x;
                }
            }
            let inner_w = if (wu as f32 / hu as f32) > (16.0 / 9.0) * 1.05 {
                hu as f32 * (16.0 / 9.0)
            } else {
                wu as f32
            };
            let hud_x = (wu as f32 - inner_w) * 0.5;
            let cx = (hud_x + inner_w * 0.50) as usize;
            let cy = (hu as f32 * 0.812) as usize;
            for dy in -4isize..=4isize {
                for dx in -4isize..=4isize {
                    let px = (cx as isize + dx).clamp(0, wu as isize - 1) as usize;
                    let py = (cy as isize + dy).clamp(0, hu as isize - 1) as usize;
                    nv12[py * wu + px] = 225;
                }
            }
            assert!(publish_nv12_hud_sample_strided_at(&nv12, w, h, wu, 99_000));
            let (m, pts) = read_shared_nv12_hud_metrics_with_pts(0.50, 0.812).expect("scaled roi");
            assert_eq!(pts, 99_000);
            assert!(m.center_luma > m.border_luma, "res={w}x{h} center={} border={}", m.center_luma, m.border_luma);
        }

        invalidate_shared_nv12_hud_cache();
        assert!(read_shared_nv12_hud_metrics_with_pts(0.50, 0.812).is_none());
    }

    #[test]
    fn test_synthetic_nv12_frames_kill_victory_empty_and_stale() {
        let w = 1920u32;
        let h = 1080u32;
        let wu = w as usize;
        let hu = h as usize;
        let y_bytes = wu * hu;
        let uv_bytes = y_bytes / 2;

        let make_nv12 = |fill_y: u8| -> Vec<u8> {
            let mut buf = vec![fill_y; y_bytes + uv_bytes];
            for v in &mut buf[y_bytes..] {
                *v = 128;
            }
            buf
        };

        let paint_checkered_gold_banner = |buf: &mut [u8], norm_cx: f32, norm_cy: f32| {
            let cx = (wu as f32 * norm_cx) as isize;
            let cy = (hu as f32 * norm_cy) as isize;
            for dy in -12isize..=12isize {
                for dx in -12isize..=12isize {
                    let px = (cx + dx).clamp(0, wu as isize - 2) as usize;
                    let py = (cy + dy).clamp(0, hu as isize - 2) as usize;
                    let checker = ((dx + dy) & 1) == 0;
                    buf[py * wu + px] = if checker { 215 } else { 95 };
                    if dy.abs() <= 9 && dx.abs() <= 9 {
                        let uv_off = y_bytes + (py / 2) * wu + (px & !1);
                        buf[uv_off] = 32;
                        buf[uv_off + 1] = 156;
                    }
                }
            }
        };

        let empty_frame = make_nv12(48);
        assert!(publish_nv12_hud_sample_strided_at(&empty_frame, w, h, wu, 10_000));
        let (m_empty, pts_empty) =
            read_shared_nv12_hud_metrics_with_pts(0.50, 0.812).expect("empty nv12 sample");
        assert_eq!(pts_empty, 10_000);
        assert!((m_empty.center_luma - m_empty.border_luma).abs() < 2.0);
        assert!(m_empty.edge_density < 0.05);

        let mut kill_frame = make_nv12(44);
        paint_checkered_gold_banner(&mut kill_frame, 0.50, 0.812);
        assert!(publish_nv12_hud_sample_strided_at(&kill_frame, w, h, wu, 10_200));
        let (m_kill, pts_kill) =
            read_shared_nv12_hud_metrics_with_pts(0.50, 0.812).expect("kill nv12 sample");
        assert_eq!(pts_kill, 10_200);
        assert!(m_kill.center_luma - m_kill.border_luma > 26.0);
        assert!(m_kill.edge_density > 0.15);
        assert!(m_kill.gold_teal_ratio >= 0.015);
        assert!(m_kill.red_hit_arms < 3);

        let mut victory_frame = make_nv12(40);
        paint_checkered_gold_banner(&mut victory_frame, 0.50, 0.175);
        assert!(publish_nv12_hud_sample_strided_at(&victory_frame, w, h, wu, 20_500));
        let (m_vic, pts_vic) =
            read_shared_nv12_hud_metrics_with_pts(0.50, 0.175).expect("victory nv12 sample");
        assert_eq!(pts_vic, 20_500);
        assert!(m_vic.center_luma - m_vic.border_luma > 34.0);
        assert!(m_vic.edge_density > 0.18);

        if let Some(mtx) = SHARED_NV12_HUD_CACHE.get() {
            if let Ok(mut guard) = mtx.lock() {
                guard.updated_at = Some(Instant::now() - Duration::from_millis(2_600));
            }
        }
        assert!(read_shared_nv12_hud_metrics_with_pts(0.50, 0.812).is_none());

        assert!(publish_nv12_hud_sample_strided_at(&kill_frame, w, h, wu, 21_000));
        invalidate_shared_nv12_hud_cache();
        assert!(read_shared_nv12_hud_metrics_with_pts(0.50, 0.812).is_none());
    }
}
