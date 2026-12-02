#![allow(dead_code, unused_imports)]
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;
use crossbeam_channel::Sender;
use eframe::egui::TextureHandle;
use crate::clips::ClipItem;
use crate::gui::UiAsyncMessage;

pub fn is_highlight_clip(clip: &ClipItem) -> bool {
    crate::clips::is_highlight_clip_item(clip)
}

pub fn inferred_clip_kills(clip: &ClipItem) -> u32 {
    crate::clips::count_verified_kills_in_markers(
        &clip.events,
        clip.kills,
        clip.primary_highlight,
    )
}

pub struct ThumbnailLruCache {
    pub(crate) map: HashMap<u64, TextureHandle>,
    pub(crate) order: VecDeque<u64>,
    pub(crate) capacity: usize,
}

impl ThumbnailLruCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            map: HashMap::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
            capacity: capacity.max(8),
        }
    }

    pub fn get(&mut self, clip_id: u64) -> Option<&TextureHandle> {
        if self.map.contains_key(&clip_id) {
            if self.order.back() != Some(&clip_id) {
                self.order.retain(|&k| k != clip_id);
                self.order.push_back(clip_id);
            }
            self.map.get(&clip_id)
        } else {
            None
        }
    }

    pub fn insert(&mut self, clip_id: u64, handle: TextureHandle) {
        if self.map.contains_key(&clip_id) {
            self.order.retain(|&k| k != clip_id);
        } else if self.map.len() >= self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.map.remove(&evicted);
            }
        }
        self.order.push_back(clip_id);
        self.map.insert(clip_id, handle);
    }

    pub fn remove(&mut self, clip_id: u64) {
        self.map.remove(&clip_id);
        self.order.retain(|&k| k != clip_id);
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    pub fn memory_bytes(&self) -> usize {
        self.map.len() * (crate::clips::THUMBNAIL_CACHE_WIDTH as usize) * (crate::clips::THUMBNAIL_CACHE_HEIGHT as usize) * 4
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ThumbnailPriority {
    Visible = 0,
    Neighbour = 1,
    Background = 2,
}

#[derive(Clone, Debug)]
pub struct ThumbnailJob {
    pub clip_id: u64,
    pub video_path: PathBuf,
    pub thumb_path: PathBuf,
    pub duration_secs: f64,
    pub priority: ThumbnailPriority,
}

struct ThumbnailQueueState {
    jobs: Vec<ThumbnailJob>,
    inflight: HashSet<u64>,
    cancelled: HashSet<u64>,
}

pub struct BoundedThumbnailPool {
    state: Arc<(Mutex<ThumbnailQueueState>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

impl BoundedThumbnailPool {
    pub fn new(
        worker_count: usize,
        tx: Sender<UiAsyncMessage>,
        ctx: eframe::egui::Context,
    ) -> Self {
        let count = worker_count.clamp(1, 2);
        let state = Arc::new((
            Mutex::new(ThumbnailQueueState {
                jobs: Vec::new(),
                inflight: HashSet::new(),
                cancelled: HashSet::new(),
            }),
            Condvar::new(),
        ));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::with_capacity(count);

        for idx in 0..count {
            let st_clone = Arc::clone(&state);
            let stop_clone = Arc::clone(&stop_flag);
            let tx_clone = tx.clone();
            let ctx_clone = ctx.clone();
            if let Ok(h) = std::thread::Builder::new()
                .name(format!("clotch-thumb-pool-{idx}"))
                .spawn(move || {
                    let _ = crate::recorder::priority::set_background_priority();
                    let mut last_thumb_wake: Option<Instant> = None;
                    loop {
                        let job_opt = {
                            let (lock, cvar) = &*st_clone;
                            let mut guard = match lock.lock() {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                            while guard.jobs.is_empty() && !stop_clone.load(Ordering::Acquire) {
                                guard = match cvar.wait(guard) {
                                    Ok(g) => g,
                                    Err(p) => p.into_inner(),
                                };
                            }
                            if stop_clone.load(Ordering::Acquire) {
                                return;
                            }
                            guard.jobs.sort_by_key(|j| j.priority);
                            let picked = if !guard.jobs.is_empty() {
                                Some(guard.jobs.remove(0))
                            } else {
                                None
                            };
                            if let Some(ref j) = picked {
                                guard.inflight.insert(j.clip_id);
                                guard.cancelled.remove(&j.clip_id);
                            }
                            picked
                        };

                        let Some(job) = job_opt else {
                            continue;
                        };

                        let is_cancelled = |cid: u64| -> bool {
                            let (lock, _) = &*st_clone;
                            let g = match lock.lock() {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                            g.cancelled.contains(&cid)
                        };

                        if !is_cancelled(job.clip_id) {
                            let cached_hit = crate::clips::load_cached_thumbnail_bounded_aspect(
                                &job.thumb_path,
                                crate::clips::THUMBNAIL_CACHE_WIDTH,
                                crate::clips::THUMBNAIL_CACHE_HEIGHT,
                            )
                            .and_then(|(w, h, rgba)| {
                                if is_nearly_black_rgba(&rgba, w, h) {
                                    let _ = std::fs::remove_file(&job.thumb_path);
                                    None
                                } else {
                                    Some((w, h, rgba))
                                }
                            });

                            if let Some((cached_w, cached_h, cached_rgba)) = cached_hit {
                                if !is_cancelled(job.clip_id) {
                                    let _ = tx_clone.send(UiAsyncMessage::ThumbnailLoaded {
                                        clip_id: job.clip_id,
                                        width: cached_w,
                                        height: cached_h,
                                        rgba: cached_rgba,
                                    });
                                    // Throttle thumbnail-ready repaints to <= 60Hz when scrolling clip grid.
                                    if last_thumb_wake
                                        .map_or(true, |t| t.elapsed() >= std::time::Duration::from_millis(16))
                                    {
                                        crate::gui::request_single_repaint(&ctx_clone);
                                        last_thumb_wake = Some(Instant::now());
                                    }
                                }
                            } else {
                                crate::editor::timeline::yield_briefly_during_playback_prime(
                                    &AtomicBool::new(false),
                                    &stop_clone,
                                );
                                if is_cancelled(job.clip_id) || stop_clone.load(Ordering::Acquire) {
                                    let (lock, _) = &*st_clone;
                                    if let Ok(mut g) = lock.lock() {
                                        g.inflight.remove(&job.clip_id);
                                        g.cancelled.remove(&job.clip_id);
                                    }
                                    continue;
                                }
                                let (target_w, target_h) =
                                    if let Ok(meta) = crate::editor::probe_clip_lightweight(&job.video_path) {
                                        if meta.width > 0 && meta.height > 0 {
                                            let max_w = crate::clips::THUMBNAIL_CACHE_WIDTH as f64;
                                            let max_h = crate::clips::THUMBNAIL_CACHE_HEIGHT as f64;
                                            let scale = (max_w / meta.width as f64)
                                                .min(max_h / meta.height as f64);
                                            let tw = (((meta.width as f64 * scale).round() as u32)
                                                .max(32)
                                                & !1)
                                                .min(crate::clips::THUMBNAIL_CACHE_WIDTH);
                                            let th = (((meta.height as f64 * scale).round() as u32)
                                                .max(32)
                                                & !1)
                                                .min(crate::clips::THUMBNAIL_CACHE_HEIGHT);
                                            (tw.max(2), th.max(2))
                                        } else {
                                            (
                                                crate::clips::THUMBNAIL_CACHE_WIDTH,
                                                crate::clips::THUMBNAIL_CACHE_HEIGHT,
                                            )
                                        }
                                    } else {
                                        (
                                            crate::clips::THUMBNAIL_CACHE_WIDTH,
                                            crate::clips::THUMBNAIL_CACHE_HEIGHT,
                                        )
                                    };
                                let expected_bytes = (target_w as usize) * (target_h as usize) * 4;
                                let initial_ms = ((job.duration_secs * 250.0) as u64).min(2_500);
                                let dur_ms = (job.duration_secs.max(0.5) * 1000.0) as u64;
                                let mut best_rgba: Option<Vec<u8>> = None;
                                let mut found_non_black = false;

                                for probe_ms in [initial_ms, dur_ms / 2] {
                                    if is_cancelled(job.clip_id) {
                                        break;
                                    }
                                    if let Some(rgba) = crate::editor::extract_mp4_single_keyframe_fast(
                                        &job.video_path,
                                        probe_ms,
                                        target_w,
                                        target_h,
                                    ) {
                                        if rgba.len() == expected_bytes {
                                            if !is_nearly_black_rgba(&rgba, target_w, target_h) {
                                                best_rgba = Some(rgba);
                                                found_non_black = true;
                                                break;
                                            } else if best_rgba.is_none() {
                                                best_rgba = Some(rgba);
                                            }
                                        }
                                    }
                                }

                                if !found_non_black && !is_cancelled(job.clip_id) {
                                    for pct in [25u64, 50u64, 75u64] {
                                        if is_cancelled(job.clip_id) {
                                            break;
                                        }
                                        let probe_ms = dur_ms.saturating_mul(pct) / 100;
                                        if let Ok(rgba) = crate::editor::extract_frame_rgba(
                                            &job.video_path,
                                            probe_ms,
                                            target_w,
                                            target_h,
                                        ) {
                                            if rgba.len() == expected_bytes {
                                                if !is_nearly_black_rgba(&rgba, target_w, target_h) {
                                                    best_rgba = Some(rgba);
                                                    found_non_black = true;
                                                    break;
                                                } else if best_rgba.is_none() {
                                                    best_rgba = Some(rgba);
                                                }
                                            }
                                        }
                                    }
                                }

                                if let Some(rgba) = best_rgba {
                                    if !is_cancelled(job.clip_id) {
                                        if found_non_black {
                                            let _ = crate::clips::encode_and_store_thumbnail_jpeg(
                                                &job.thumb_path,
                                                target_w,
                                                target_h,
                                                &rgba,
                                                crate::clips::DEFAULT_THUMB_CACHE_QUOTA_BYTES,
                                            );
                                        }
                                        let _ = tx_clone.send(UiAsyncMessage::ThumbnailLoaded {
                                            clip_id: job.clip_id,
                                            width: target_w,
                                            height: target_h,
                                            rgba,
                                        });
                                        if last_thumb_wake
                                            .map_or(true, |t| t.elapsed() >= std::time::Duration::from_millis(16))
                                        {
                                            crate::gui::request_single_repaint(&ctx_clone);
                                            last_thumb_wake = Some(Instant::now());
                                        }
                                    }
                                } else if !is_cancelled(job.clip_id) {
                                    let _ = tx_clone.send(UiAsyncMessage::ThumbnailLoaded {
                                        clip_id: job.clip_id,
                                        width: 0,
                                        height: 0,
                                        rgba: Vec::new(),
                                    });
                                }
                            }
                        }

                        let (lock, _) = &*st_clone;
                        if let Ok(mut g) = lock.lock() {
                            g.inflight.remove(&job.clip_id);
                            g.cancelled.remove(&job.clip_id);
                        }
                    }
                })
            {
                handles.push(h);
            }
        }

        Self {
            state,
            stop_flag,
            handles,
        }
    }

    pub fn submit_progressive_batch(
        &self,
        jobs: Vec<ThumbnailJob>,
        active_window_ids: &HashSet<u64>,
    ) {
        let (lock, cvar) = &*self.state;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.jobs.retain(|j| {
            if j.priority == ThumbnailPriority::Visible && !active_window_ids.contains(&j.clip_id) {
                return false;
            }
            true
        });
        let inflight_copy: Vec<u64> = guard.inflight.iter().copied().collect();
        for cid in inflight_copy {
            if !active_window_ids.contains(&cid) {
                guard.cancelled.insert(cid);
            }
        }
        for job in jobs {
            guard.cancelled.remove(&job.clip_id);
            if guard.inflight.contains(&job.clip_id) {
                continue;
            }
            if let Some(existing) = guard.jobs.iter_mut().find(|j| j.clip_id == job.clip_id) {
                if job.priority < existing.priority {
                    existing.priority = job.priority;
                }
            } else {
                guard.jobs.push(job);
            }
        }
        guard.jobs.sort_by_key(|j| j.priority);
        cvar.notify_all();
    }
}

impl BoundedThumbnailPool {
    pub fn shutdown_nonblocking(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        let (lock, cvar) = &*self.state;
        if let Ok(mut g) = lock.lock() {
            g.jobs.clear();
            let inflight_ids: Vec<u64> = g.inflight.iter().copied().collect();
            for cid in inflight_ids {
                g.cancelled.insert(cid);
            }
        }
        cvar.notify_all();
        self.handles.clear();
    }
}

impl Drop for BoundedThumbnailPool {
    fn drop(&mut self) {
        self.shutdown_nonblocking();
    }
}
fn is_nearly_black_rgba(rgba: &[u8], w: u32, h: u32) -> bool {
    let wi = w as usize;
    let hi = h as usize;
    if wi == 0 || hi == 0 || rgba.len() < wi * hi * 4 {
        return true;
    }
    let step_x = (wi / 16).max(1);
    let step_y = (hi / 16).max(1);
    let mut sum_luma: u64 = 0;
    let mut max_luma: u64 = 0;
    let mut count: u64 = 0;
    let mut y = 0usize;
    while y < hi {
        let mut x = 0usize;
        while x < wi {
            let off = (y * wi + x) * 4;
            let r = rgba[off] as u64;
            let g = rgba[off + 1] as u64;
            let b = rgba[off + 2] as u64;
            let luma = (77 * r + 150 * g + 29 * b) >> 8;
            sum_luma += luma;
            if luma > max_luma {
                max_luma = luma;
            }
            count += 1;
            x += step_x;
        }
        y += step_y;
    }
    count == 0 || ((sum_luma / count) < 8 && max_luma < 20)
}