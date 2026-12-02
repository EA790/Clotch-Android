use bytes::{Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PACKET_SLAB_BYTES: usize = 2 * 1024 * 1024;
const HOT_VIDEO_RESIDENT_BUDGET_BYTES: usize = 80 * 1024 * 1024;
const BASE_MAX_VIDEO_BYTES: usize = 32 * 1024 * 1024;
const SPILL_FILE_MAX_BYTES: u64 = 720 * 1024 * 1024;

static ORPHAN_SPILL_CLEANED: OnceLock<()> = OnceLock::new();

pub(crate) fn hot_video_resident_budget_bytes() -> usize {
    HOT_VIDEO_RESIDENT_BUDGET_BYTES
}

pub fn spill_budget_bytes() -> usize {
    SPILL_FILE_MAX_BYTES as usize
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
            fn GetExitCodeProcess(handle: isize, exit_code: *mut u32) -> i32;
            fn CloseHandle(handle: isize) -> i32;
        }
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h == 0 {
                return false;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(h, &mut code) != 0;
            let _ = CloseHandle(h);
            ok && code == STILL_ACTIVE
        }
    }
    #[cfg(not(windows))]
    {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
}

pub fn cleanup_orphaned_spill_files() -> usize {
    let mut removed = 0usize;
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix("clotch_ring_") else {
            continue;
        };
        if !rest.ends_with(".bin") {
            continue;
        }
        let Some((pid_str, _)) = rest.split_once('_') else {
            continue;
        };
        if let Ok(pid) = pid_str.parse::<u32>() {
            if !is_pid_alive(pid) && std::fs::remove_file(&path).is_ok() {
                removed = removed.saturating_add(1);
            }
        }
    }
    removed
}
const BASE_MAX_AUDIO_BYTES: usize = 4 * 1024 * 1024;
const DISCONTINUITY_MS: u64 = 250;
const KEYFRAME_LOOKBACK_MS: u64 = 5_000;
const MAX_VIDEO_GAP_MS: u64 = 3_000;

static PACKET_POOL: OnceLock<parking_lot::Mutex<BytesMut>> = OnceLock::new();
static SPILL_COUNTER: AtomicU64 = AtomicU64::new(1);

pub fn alloc_pooled_bytes(src: &[u8]) -> Bytes {
    if src.is_empty() {
        return Bytes::new();
    }
    if src.len() > PACKET_SLAB_BYTES / 2 {
        return Bytes::copy_from_slice(src);
    }
    let pool = PACKET_POOL.get_or_init(|| parking_lot::Mutex::new(BytesMut::with_capacity(PACKET_SLAB_BYTES)));
    let mut slab = pool.lock();
    if slab.capacity().saturating_sub(slab.len()) < src.len() {
        *slab = BytesMut::with_capacity(PACKET_SLAB_BYTES);
    }
    slab.extend_from_slice(src);
    slab.split().freeze()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PacketKind {
    Video,
    Audio,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureContext {
    #[default]
    Desktop = 0,
    Game = 1,
    Social = 2,
    Media = 3,
}

impl CaptureContext {
    pub fn from_usize(v: usize) -> Self {
        match v {
            1 => Self::Game,
            2 => Self::Social,
            3 => Self::Media,
            _ => Self::Desktop,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Game => "Game",
            Self::Social => "Social",
            Self::Media => "Media",
            Self::Desktop => "Desktop",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicEncodedStem {
    pub id: String,
    pub executable: String,
    pub display_name: String,
    pub icon_path: Option<String>,
    pub data: Bytes,
}

#[derive(Clone, Debug, Default)]
pub struct AudioStemPackets {
    pub game: Bytes,
    pub discord: Bytes,
    pub mic: Bytes,
    pub other: Bytes,
    pub dynamic_stems: Vec<DynamicEncodedStem>,
}

#[derive(Clone, Debug)]
pub struct CompressedPacket {
    pub kind: PacketKind,
    pub pts_ms: u64,
    pub pts: i64,
    pub dts: i64,
    pub duration: i64,
    pub is_keyframe: bool,
    pub data: Bytes,
    pub stems: Option<Arc<AudioStemPackets>>,
}

impl CompressedPacket {
    pub fn byte_footprint(&self) -> usize {
        let base = self.data.len();
        if let Some(ref s) = self.stems {
            let dyn_bytes: usize = s.dynamic_stems.iter().map(|d| d.data.len()).sum();
            base + s.game.len() + s.discord.len() + s.mic.len() + s.other.len() + dyn_bytes
        } else {
            base
        }
    }
}

fn find_free_off(tail: u64, cap: u64, need: u64, live: &[(u64, u64)]) -> Option<u64> {
    if need == 0 {
        return Some(tail.min(cap));
    }
    if need > cap {
        return None;
    }
    let mut used: Vec<(u64, u64)> = live
        .iter()
        .copied()
        .filter(|&(lo, hi)| lo < hi && lo < cap)
        .map(|(lo, hi)| (lo, hi.min(cap)))
        .collect();
    if used.is_empty() {
        return if tail.saturating_add(need) <= cap {
            Some(tail)
        } else {
            Some(0)
        };
    }
    used.sort_unstable_by_key(|&(lo, _)| lo);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(used.len());
    for (lo, hi) in used {
        if let Some(last) = merged.last_mut() {
            if lo <= last.1 {
                last.1 = last.1.max(hi);
                continue;
            }
        }
        merged.push((lo, hi));
    }
    let mut gaps: Vec<(u64, u64)> = Vec::with_capacity(merged.len() + 1);
    let mut cur = 0u64;
    for (lo, hi) in merged {
        if lo > cur {
            gaps.push((cur, lo));
        }
        cur = cur.max(hi);
    }
    if cur < cap {
        gaps.push((cur, cap));
    }
    for &(lo, hi) in &gaps {
        let start = lo.max(tail);
        if hi.saturating_sub(start) >= need {
            return Some(start);
        }
    }
    for &(lo, hi) in &gaps {
        if hi.saturating_sub(lo) >= need {
            return Some(lo);
        }
    }
    None
}

fn locs_span(locs: &[(u64, (u64, u32))]) -> Option<(u64, u64)> {
    locs.iter().fold(None::<(u64, u64)>, |acc, &(_, (off, len))| {
        let end = off.saturating_add(len as u64);
        Some(match acc {
            Some((lo, hi)) => (lo.min(off), hi.max(end)),
            None => (off, end),
        })
    })
}

struct SpillFile {
    path: PathBuf,
    file: File,
    tail: u64,
    cap: u64,
}

impl SpillFile {
    fn open_with_cap(cap: u64) -> Option<Self> {
        let id = SPILL_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "clotch_ring_{}_{}.bin",
            std::process::id(),
            id
        ));
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true).truncate(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x0000_0100;
            opts.attributes(FILE_ATTRIBUTE_TEMPORARY);
        }
        let file = opts.open(&path).ok()?;
        Some(Self {
            path,
            file,
            tail: 0,
            cap: cap.max(1),
        })
    }

    fn append_gop(
        &mut self,
        slots: &[(u64, Bytes)],
        live: &[(u64, u64)],
    ) -> Option<Vec<(u64, (u64, u32))>> {
        let total_len: usize = slots.iter().map(|(_, d)| d.len()).sum();
        if total_len == 0 {
            return Some(Vec::new());
        }
        let need = total_len as u64;
        let base_off = find_free_off(self.tail, self.cap, need, live)?;
        let mut combined = Vec::with_capacity(total_len);
        let mut locs = Vec::with_capacity(slots.len());
        let mut rel = 0u64;
        for (ts_ms, data) in slots {
            let chunk_len = u32::try_from(data.len()).ok()?;
            combined.extend_from_slice(data);
            locs.push((*ts_ms, (base_off.saturating_add(rel), chunk_len)));
            rel = rel.saturating_add(data.len() as u64);
        }
        self.file.seek(SeekFrom::Start(base_off)).ok()?;
        self.file.write_all(&combined).ok()?;
        self.tail = base_off.saturating_add(need);
        if self.tail >= self.cap {
            self.tail = 0;
        }
        Some(locs)
    }

    fn reset(&mut self) {
        let _ = self.file.set_len(0);
        let _ = self.file.seek(SeekFrom::Start(0));
        self.tail = 0;
    }
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

struct VideoSlot {
    ts_ms: u64,
    ctx: CaptureContext,
    pkt: Arc<CompressedPacket>,
    payload_len: usize,
    spill: Option<(u64, u32)>,
}

struct GopSegment {
    id: u64,
    start_ms: u64,
    end_ms: u64,
    slots: VecDeque<VideoSlot>,
    resident_bytes: usize,
    total_bytes: usize,
    spilled: bool,
    spill_pending: bool,
    spill_span: Option<(u64, u64)>,
    pin_count: Arc<AtomicUsize>,
    codec_info: Option<super::encoder::CodecContextInfo>,
}

pub struct GopPinGuard {
    seg_id: u64,
    start_ms: u64,
    end_ms: u64,
    pin_count: Arc<AtomicUsize>,
}

impl Drop for GopPinGuard {
    fn drop(&mut self) {
        self.pin_count.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct ClipSnapshot {
    ring: RingBuffer<CompressedPacket>,
    gops: Vec<GopPinGuard>,
    audio_packets: Vec<Arc<CompressedPacket>>,
    start_pts_ms: u64,
    end_pts_ms: u64,
    spill_path: Option<PathBuf>,
    target_ctx: Option<CaptureContext>,
    codec_info: Option<super::encoder::CodecContextInfo>,
}

impl ClipSnapshot {
    pub fn codec_info(&self) -> Option<&super::encoder::CodecContextInfo> {
        self.codec_info.as_ref()
    }

    pub fn is_empty(&self) -> bool {
        self.gops.is_empty()
    }

    pub fn pinned_gop_count(&self) -> usize {
        self.gops.len()
    }

    pub fn requested_start_pts_ms(&self) -> u64 {
        self.start_pts_ms
    }

    pub fn requested_end_pts_ms(&self) -> u64 {
        self.end_pts_ms
    }

    pub fn first_video_pts_ms(&self) -> Option<u64> {
        self.gops.first().map(|g| g.start_ms)
    }

    pub fn last_video_pts_ms(&self) -> Option<u64> {
        self.gops.last().map(|g| {
            if self.end_pts_ms == 0 || self.end_pts_ms == u64::MAX {
                g.end_ms
            } else {
                g.end_ms.min(self.end_pts_ms.saturating_add(34))
            }
        })
    }

    pub fn audio_packets(&self) -> &[Arc<CompressedPacket>] {
        &self.audio_packets
    }

    pub fn keyframe_timestamps_ms(&self) -> Vec<u64> {
        let Some(base) = self.first_video_pts_ms() else {
            return Vec::new();
        };
        self.gops
            .iter()
            .map(|g| g.start_ms.saturating_sub(base))
            .collect()
    }

    pub fn duration_secs(&self) -> Result<f64, &'static str> {
        if self.gops.is_empty() {
            return Err("snapshot contains no video packets");
        }
        let first_ms = self.first_video_pts_ms().unwrap_or(0);
        let last_ms = self.last_video_pts_ms().unwrap_or(first_ms);
        let span_ms = last_ms.saturating_sub(first_ms);
        let dur_secs = (span_ms.max(16) as f64) / 1000.0;
        if !(dur_secs.is_finite() && dur_secs > 0.0) {
            return Err("snapshot duration is not positive");
        }
        Ok(dur_secs)
    }

    pub fn for_each_video_gop<F>(&self, mut on_gop: F) -> Result<(), String>
    where
        F: FnMut(&[Arc<CompressedPacket>]) -> Result<(), String>,
    {
        if self.gops.is_empty() {
            return Ok(());
        }
        let end_limit = if self.end_pts_ms == 0 || self.end_pts_ms == u64::MAX {
            None
        } else {
            Some(self.end_pts_ms.saturating_add(34))
        };
        let mut reader_file: Option<File> = None;
        let mut gop_packets: Vec<Arc<CompressedPacket>> = Vec::with_capacity(64);

        for pin in &self.gops {
            let (pending_slots, fallback_path): (
                Vec<(Arc<CompressedPacket>, Option<(u64, u32)>)>,
                Option<PathBuf>,
            ) = {
                let lane = self.ring.video_lane.lock();
                let path_opt = lane.spill_path.clone();
                let slots = if let Some(seg) = lane.segments.iter().find(|s| s.id == pin.seg_id) {
                    let mut out = Vec::with_capacity(seg.slots.len());
                    for slot in &seg.slots {
                        if let Some(lim) = end_limit {
                            if slot.ts_ms > lim {
                                break;
                            }
                        }
                        if let Some(ctx_filter) = self.target_ctx {
                            if slot.ctx != ctx_filter {
                                if out.is_empty() {
                                    continue;
                                }
                                break;
                            }
                        }
                        out.push((Arc::clone(&slot.pkt), slot.spill));
                    }
                    out
                } else {
                    Vec::new()
                };
                (slots, path_opt)
            };

            gop_packets.clear();
            let spilled_bounds = pending_slots
                .iter()
                .filter_map(|(_, loc)| *loc)
                .fold(None::<(u64, u64)>, |acc, (off, len)| {
                    let end = off.saturating_add(len as u64);
                    Some(match acc {
                        Some((lo, hi)) => (lo.min(off), hi.max(end)),
                        None => (off, end),
                    })
                });
            let gop_spill_buf: Option<(u64, Bytes)> = if let Some((lo, hi)) = spilled_bounds {
                if reader_file.is_none() {
                    let path = self
                        .spill_path
                        .as_ref()
                        .or(fallback_path.as_ref())
                        .ok_or_else(|| {
                            let msg = "spilled GOP missing spill file path".to_string();
                            super::diag::log_line("RING_SPILL_READ_ERR", &msg);
                            msg
                        })?;
                    reader_file = Some(File::open(path).map_err(|e| {
                        let msg = format!("failed to open spill file: {e}");
                        super::diag::log_line("RING_SPILL_READ_ERR", &msg);
                        msg
                    })?);
                }
                let total_len = hi.saturating_sub(lo) as usize;
                let mut raw = vec![0u8; total_len];
                if let Some(ref mut rf) = reader_file {
                    rf.seek(SeekFrom::Start(lo)).map_err(|e| {
                        let msg = format!("spill seek failed at offset={lo}: {e}");
                        super::diag::log_line("RING_SPILL_READ_ERR", &msg);
                        msg
                    })?;
                    rf.read_exact(&mut raw).map_err(|e| {
                        let msg = format!("spill read_exact failed len={total_len}: {e}");
                        super::diag::log_line("RING_SPILL_READ_ERR", &msg);
                        msg
                    })?;
                }
                Some((lo, Bytes::from(raw)))
            } else {
                None
            };

            for (pkt, spill_loc) in pending_slots {
                if let Some((off, len)) = spill_loc {
                    let Some((base_off, ref gop_bytes)) = gop_spill_buf else {
                        let msg = "missing contiguous spill buffer for packet".to_string();
                        super::diag::log_line("RING_SPILL_READ_ERR", &msg);
                        return Err(msg);
                    };
                    let rel_start = off.saturating_sub(base_off) as usize;
                    let rel_end = rel_start.saturating_add(len as usize);
                    if rel_end > gop_bytes.len() {
                        let msg = format!(
                            "spill slice out of bounds: {rel_start}..{rel_end} > {}",
                            gop_bytes.len()
                        );
                        super::diag::log_line("RING_SPILL_READ_ERR", &msg);
                        return Err(msg);
                    }
                    gop_packets.push(Arc::new(CompressedPacket {
                        kind: pkt.kind,
                        pts_ms: pkt.pts_ms,
                        pts: pkt.pts,
                        dts: pkt.dts,
                        duration: pkt.duration,
                        is_keyframe: pkt.is_keyframe,
                        data: gop_bytes.slice(rel_start..rel_end),
                        stems: None,
                    }));
                } else {
                    gop_packets.push(pkt);
                }
            }
            if !gop_packets.is_empty() {
                on_gop(&gop_packets)?;
            }
            gop_packets.clear();
        }
        Ok(())
    }
}

struct VideoLaneState {
    segments: VecDeque<GopSegment>,
    total_packets: usize,
    resident_bytes: usize,
    total_bytes: usize,
    spill_path: Option<PathBuf>,
    generation: u64,
    spill_epoch: u64,
    spill_dirty: bool,
    next_seg_id: u64,
}

enum SpillCommand {
    Write {
        generation: u64,
        epoch: u64,
        segs: Vec<(u64, Vec<(u64, Bytes)>)>,
    },
    Reset {
        epoch: u64,
    },
}

type RawPacketEntry = (u64, CaptureContext, Arc<CompressedPacket>);

struct AudioLaneState {
    items: VecDeque<RawPacketEntry>,
    bytes: usize,
}

#[derive(Clone)]
pub struct RingBuffer<T = CompressedPacket> {
    video_lane: Arc<parking_lot::Mutex<VideoLaneState>>,
    audio_items: Arc<parking_lot::Mutex<AudioLaneState>>,
    spill_tx: Arc<parking_lot::Mutex<Option<crossbeam_channel::Sender<SpillCommand>>>>,
    spill_gen: Arc<AtomicU64>,
    spill_epoch: Arc<AtomicU64>,
    resident_budget_bytes: usize,
    spill_cap_bytes: u64,
    max_duration_ms: Arc<AtomicU64>,
    budget_retention_ms: Arc<AtomicU64>,
    max_clip_ms: Arc<AtomicU64>,
    max_video_bytes: Arc<AtomicUsize>,
    max_audio_bytes: Arc<AtomicUsize>,
    video_bytes: Arc<AtomicUsize>,
    audio_bytes: Arc<AtomicUsize>,
    active_context: Arc<AtomicUsize>,
    last_video_pts_ms: Arc<AtomicU64>,
    pause_offset_ms: Arc<AtomicU64>,
    watermark_waiters: Arc<AtomicUsize>,
    watermark_state: Arc<(parking_lot::Mutex<u64>, parking_lot::Condvar)>,
    _phantom: std::marker::PhantomData<T>,
}

pub fn discontinuity_ms(_tier: u8) -> u64 {
    DISCONTINUITY_MS
}

static LAST_DISCONTINUITY_LOG_MS: AtomicU64 = AtomicU64::new(0);
static LAST_CAP_HIT_LOG_MS: AtomicU64 = AtomicU64::new(0);
static LAST_LATE_KEYFRAME_LOG_MS: AtomicU64 = AtomicU64::new(0);
static LAST_VIDEO_GAP_LOG_MS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn try_rate_limit(stamp: &AtomicU64, window_ms: u64) -> bool {
    let now = now_epoch_ms().max(1);
    loop {
        let prev = stamp.load(Ordering::Acquire);
        if prev != 0 && now.saturating_sub(prev) < window_ms {
            return false;
        }
        if stamp
            .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
    }
}

pub const RETENTION_SAFETY_MARGIN_MS: u64 = 5_000;
static RETENTION_CLAMP_LOGGED: AtomicBool = AtomicBool::new(false);

pub fn validate_and_clamp_retention_ms(
    pre_roll_ms: u64,
    max_clip_duration_ms: u64,
    safety_margin_ms: u64,
    video_bitrate_bps: u64,
    total_budget_bytes: usize,
) -> (u64, bool) {
    let overhead_ms = pre_roll_ms.saturating_add(safety_margin_ms);
    let required_ms = overhead_ms.saturating_add(max_clip_duration_ms);
    let bytes_per_sec = (video_bitrate_bps / 8).max(1) as u128;
    let supported_ms = ((total_budget_bytes as u128)
        .saturating_mul(1000)
        / bytes_per_sec)
        .min(u64::MAX as u128) as u64;
    if required_ms <= supported_ms {
        return (max_clip_duration_ms, false);
    }
    let clamped = supported_ms
        .saturating_sub(overhead_ms)
        .max(5_000)
        .min(max_clip_duration_ms);
    if !RETENTION_CLAMP_LOGGED.swap(true, Ordering::AcqRel) {
        super::diag::log_line(
            "BUFFER_RETENTION_CLAMP",
            &format!(
                "requested_max_clip_ms={} clamped_max_clip_ms={} supported_ms={} budget_bytes={} bitrate_bps={}",
                max_clip_duration_ms, clamped, supported_ms, total_budget_bytes, video_bitrate_bps
            ),
        );
    }
    (clamped, true)
}

fn compute_dynamic_byte_caps(max_duration: Duration) -> (usize, usize) {
    let secs = max_duration.as_secs().max(5) as usize;
    let scaled_video = (secs.saturating_mul(2_900 * 1024)).max(BASE_MAX_VIDEO_BYTES);
    let scaled_audio = (secs.saturating_mul(160 * 1024)).max(BASE_MAX_AUDIO_BYTES);
    let max_safe_v = 320 * 1024 * 1024;
    let max_safe_a = 32 * 1024 * 1024;
    (scaled_video.min(max_safe_v), scaled_audio.min(max_safe_a))
}

impl RingBuffer<CompressedPacket> {
    pub fn new_with_capacities(
        max_duration: Duration,
        _video_capacity: usize,
        audio_capacity: usize,
    ) -> Self {
        let _ = ORPHAN_SPILL_CLEANED.get_or_init(|| {
            let _ = cleanup_orphaned_spill_files();
        });
        let (v_cap_bytes, a_cap_bytes) = compute_dynamic_byte_caps(max_duration);
        Self {
            video_lane: Arc::new(parking_lot::Mutex::new(VideoLaneState {
                segments: VecDeque::with_capacity(64),
                total_packets: 0,
                resident_bytes: 0,
                total_bytes: 0,
                spill_path: None,
                generation: 1,
                spill_epoch: 1,
                spill_dirty: false,
                next_seg_id: 1,
            })),
            audio_items: Arc::new(parking_lot::Mutex::new(AudioLaneState {
                items: VecDeque::with_capacity(audio_capacity.clamp(64, 512)),
                bytes: 0,
            })),
            spill_tx: Arc::new(parking_lot::Mutex::new(None)),
            spill_gen: Arc::new(AtomicU64::new(1)),
            spill_epoch: Arc::new(AtomicU64::new(1)),
            resident_budget_bytes: HOT_VIDEO_RESIDENT_BUDGET_BYTES,
            spill_cap_bytes: SPILL_FILE_MAX_BYTES,
            max_duration_ms: Arc::new(AtomicU64::new(max_duration.as_millis() as u64)),
            budget_retention_ms: Arc::new(AtomicU64::new(0)),
            max_clip_ms: Arc::new(AtomicU64::new(0)),
            max_video_bytes: Arc::new(AtomicUsize::new(v_cap_bytes)),
            max_audio_bytes: Arc::new(AtomicUsize::new(a_cap_bytes)),
            video_bytes: Arc::new(AtomicUsize::new(0)),
            audio_bytes: Arc::new(AtomicUsize::new(0)),
            active_context: Arc::new(AtomicUsize::new(CaptureContext::Desktop as usize)),
            last_video_pts_ms: Arc::new(AtomicU64::new(0)),
            pause_offset_ms: Arc::new(AtomicU64::new(0)),
            watermark_waiters: Arc::new(AtomicUsize::new(0)),
            watermark_state: Arc::new((parking_lot::Mutex::new(0), parking_lot::Condvar::new())),
            _phantom: std::marker::PhantomData,
        }
    }

    pub fn new(max_duration: Duration, max_items: usize) -> Self {
        Self::new_with_capacities(
            max_duration,
            max_items,
            (max_duration.as_secs() * 48) as usize,
        )
    }

    pub fn set_active_context(&self, ctx: CaptureContext) {
        self.active_context.store(ctx as usize, Ordering::Release);
    }

    pub fn active_context(&self) -> CaptureContext {
        CaptureContext::from_usize(self.active_context.load(Ordering::Acquire))
    }

    pub fn set_limits(&self, max_duration: Duration, _max_items: usize) {
        let (v_cap_bytes, a_cap_bytes) = compute_dynamic_byte_caps(max_duration);
        self.max_duration_ms
            .store(max_duration.as_millis() as u64, Ordering::Release);
        self.budget_retention_ms.store(0, Ordering::Release);
        self.max_clip_ms.store(0, Ordering::Release);
        self.max_video_bytes.store(v_cap_bytes, Ordering::Release);
        self.max_audio_bytes.store(a_cap_bytes, Ordering::Release);
    }

    pub fn set_limits_for_bitrate(
        &self,
        max_duration: Duration,
        video_bitrate_bps: u64,
        audio_bitrate_kbps: u32,
        audio_track_count: usize,
    ) {
        let secs = max_duration.as_secs().max(5);
        let max_v_cap: u64 = (HOT_VIDEO_RESIDENT_BUDGET_BYTES as u64).saturating_add(SPILL_FILE_MAX_BYTES);
        let max_a_cap: u64 = 64 * 1024 * 1024;
        let v_bytes = (video_bitrate_bps / 8)
            .saturating_mul(secs)
            .saturating_mul(115)
            / 100;
        let tracks = audio_track_count.max(1) as u64;
        let a_bytes = ((audio_bitrate_kbps as u64).saturating_mul(1000) / 8)
            .saturating_mul(tracks)
            .saturating_mul(secs)
            .saturating_mul(115)
            / 100;
        let v_cap_bytes = v_bytes.clamp(BASE_MAX_VIDEO_BYTES as u64, max_v_cap) as usize;
        let a_cap_bytes = a_bytes.clamp(BASE_MAX_AUDIO_BYTES as u64, max_a_cap) as usize;
        self.max_duration_ms
            .store(max_duration.as_millis() as u64, Ordering::Release);
        self.budget_retention_ms.store(0, Ordering::Release);
        self.max_clip_ms.store(0, Ordering::Release);
        self.max_video_bytes.store(v_cap_bytes, Ordering::Release);
        self.max_audio_bytes.store(a_cap_bytes, Ordering::Release);
    }

    pub fn validate_retention_for_budget(
        &self,
        pre_roll_ms: u64,
        max_clip_duration_ms: u64,
        video_bitrate_bps: u64,
        spill_budget_bytes: usize,
    ) -> (u64, bool) {
        let phys_budget = self.resident_budget_bytes.saturating_add(spill_budget_bytes);
        let total_budget = self.max_video_bytes.load(Ordering::Acquire).min(phys_budget);
        validate_and_clamp_retention_ms(
            pre_roll_ms,
            max_clip_duration_ms,
            RETENTION_SAFETY_MARGIN_MS,
            video_bitrate_bps,
            total_budget,
        )
    }

    pub fn apply_retention_budget(
        &self,
        clip_ms: u64,
        clamped: bool,
        video_bitrate_bps: u64,
        spill_budget_bytes: usize,
    ) -> u64 {
        let phys_budget = self.resident_budget_bytes.saturating_add(spill_budget_bytes);
        let cap_bytes = self.max_video_bytes.load(Ordering::Acquire).min(phys_budget);
        let bps = (video_bitrate_bps / 8).max(1) as u128;
        let budget_ms = ((cap_bytes as u128).saturating_mul(1000) / bps)
            .min(u64::MAX as u128) as u64;
        let cur_ms = self.max_duration_ms.load(Ordering::Acquire);
        let max_ret_ms = if cur_ms > budget_ms {
            budget_ms.saturating_sub(RETENTION_SAFETY_MARGIN_MS).max(5_000)
        } else {
            cur_ms
        };
        let eff_ms = if clamped {
            max_ret_ms.min(clip_ms.saturating_add(RETENTION_SAFETY_MARGIN_MS))
        } else {
            max_ret_ms
        };
        self.max_duration_ms.store(eff_ms, Ordering::Release);
        self.budget_retention_ms.store(eff_ms, Ordering::Release);
        self.max_clip_ms.store(clip_ms, Ordering::Release);
        eff_ms
    }

    pub fn max_clip_duration_ms(&self) -> u64 {
        self.max_clip_ms.load(Ordering::Acquire)
    }

    pub fn push(&self, timestamp_ms: u64, item: Arc<CompressedPacket>) {
        match item.kind {
            PacketKind::Video => self.push_video(timestamp_ms, item),
            PacketKind::Audio => self.push_audio(timestamp_ms, item),
        }
    }

    fn clear_spill_pending(lane: &mut VideoLaneState, ids: &[u64]) {
        for seg in &mut lane.segments {
            if ids.contains(&seg.id) {
                seg.spill_pending = false;
            }
        }
    }

    fn collect_cold_segments_for_spill(
        lane: &mut VideoLaneState,
        budget_bytes: usize,
    ) -> Option<(u64, u64, Vec<(u64, Vec<(u64, Bytes)>)>)> {
        if lane.resident_bytes <= budget_bytes || lane.segments.len() <= 2 {
            return None;
        }
        let keep_hot_tail = 2usize;
        let spillable_count = lane.segments.len().saturating_sub(keep_hot_tail);
        let mut remaining_resident = lane.resident_bytes;
        let mut jobs: Vec<(u64, Vec<(u64, Bytes)>)> = Vec::new();
        for seg_idx in 0..spillable_count {
            if remaining_resident <= budget_bytes {
                break;
            }
            let seg = &mut lane.segments[seg_idx];
            if seg.spilled || seg.spill_pending || seg.pin_count.load(Ordering::Acquire) > 0 {
                continue;
            }
            let mut slot_payloads = Vec::with_capacity(seg.slots.len());
            for slot in &seg.slots {
                if slot.spill.is_none() && !slot.pkt.data.is_empty() {
                    slot_payloads.push((slot.ts_ms, slot.pkt.data.clone()));
                }
            }
            if !slot_payloads.is_empty() {
                seg.spill_pending = true;
                remaining_resident = remaining_resident.saturating_sub(seg.resident_bytes);
                jobs.push((seg.id, slot_payloads));
            }
        }
        if jobs.is_empty() {
            None
        } else {
            lane.spill_dirty = true;
            Some((lane.generation, lane.spill_epoch, jobs))
        }
    }

    fn ensure_spill_worker(&self) -> Option<crossbeam_channel::Sender<SpillCommand>> {
        let mut guard = self.spill_tx.lock();
        if let Some(ref tx) = *guard {
            return Some(tx.clone());
        }
        let (tx, rx) = crossbeam_channel::bounded::<SpillCommand>(32);
        let lane_arc = Arc::clone(&self.video_lane);
        let v_bytes_arc = Arc::clone(&self.video_bytes);
        let gen_arc = Arc::clone(&self.spill_gen);
        let epoch_arc = Arc::clone(&self.spill_epoch);
        let spill_cap = self.spill_cap_bytes;
        let spawned = std::thread::Builder::new()
            .name("clotch-ring-spill".to_string())
            .spawn(move || {
                super::priority::set_low_priority();
                let mut spill_file: Option<SpillFile> = None;
                let mut cur_epoch: u64 = 1;
                while let Ok(cmd) = rx.recv() {
                    let live_epoch = epoch_arc.load(Ordering::Acquire);
                    if live_epoch > cur_epoch {
                        if let Some(ref mut sp) = spill_file {
                            sp.reset();
                        }
                        cur_epoch = live_epoch;
                    }
                    match cmd {
                        SpillCommand::Reset { epoch } => {
                            if epoch > cur_epoch {
                                if let Some(ref mut sp) = spill_file {
                                    sp.reset();
                                }
                                cur_epoch = epoch;
                            }
                        }
                        SpillCommand::Write {
                            generation,
                            epoch,
                            segs,
                        } => {
                            let req_ids: Vec<u64> = segs.iter().map(|(id, _)| *id).collect();
                            let active = epoch == cur_epoch
                                && epoch == epoch_arc.load(Ordering::Acquire)
                                && generation == gen_arc.load(Ordering::Acquire);
                            if !active {
                                let mut lane = lane_arc.lock();
                                Self::clear_spill_pending(&mut lane, &req_ids);
                            } else {
                                if spill_file.is_none() {
                                    spill_file = SpillFile::open_with_cap(spill_cap);
                                    if let Some(ref sp) = spill_file {
                                        let mut lane = lane_arc.lock();
                                        lane.spill_path = Some(sp.path.clone());
                                    }
                                }
                                if let Some(ref mut sp) = spill_file {
                                    let live_init: Option<Vec<(u64, u64)>> = {
                                        let mut lane = lane_arc.lock();
                                        if lane.generation != generation || lane.spill_epoch != epoch {
                                            Self::clear_spill_pending(&mut lane, &req_ids);
                                            None
                                        } else {
                                            Some(
                                                lane.segments
                                                    .iter()
                                                    .filter_map(|s| s.spill_span)
                                                    .collect(),
                                            )
                                        }
                                    };
                                    if let Some(mut live_spans) = live_init {
                                        let mut written: Vec<(u64, Vec<(u64, (u64, u32))>)> =
                                            Vec::with_capacity(segs.len());
                                        let mut aborted = false;
                                        for (seg_id, slots) in segs {
                                            if gen_arc.load(Ordering::Acquire) != generation
                                                || epoch_arc.load(Ordering::Acquire) != epoch
                                            {
                                                aborted = true;
                                                break;
                                            }
                                            if let Some(locs) = sp.append_gop(&slots, &live_spans) {
                                                if !locs.is_empty() {
                                                    if let Some(span) = locs_span(&locs) {
                                                        live_spans.push(span);
                                                    }
                                                    written.push((seg_id, locs));
                                                }
                                            }
                                        }
                                        let mut lane = lane_arc.lock();
                                        if aborted
                                            || lane.generation != generation
                                            || lane.spill_epoch != epoch
                                        {
                                            Self::clear_spill_pending(&mut lane, &req_ids);
                                        } else {
                                            let mut total_freed: usize = 0;
                                            for (seg_id, locs) in written {
                                                let span = locs_span(&locs);
                                                if let Some(seg) = lane
                                                    .segments
                                                    .iter_mut()
                                                    .find(|s| s.id == seg_id)
                                                {
                                                    let mut spilled_any = false;
                                                    for (ts_ms, loc) in locs {
                                                        if let Some(slot) = seg
                                                            .slots
                                                            .iter_mut()
                                                            .find(|sl| sl.ts_ms == ts_ms)
                                                        {
                                                            if slot.spill.is_none() {
                                                                slot.spill = Some(loc);
                                                                slot.pkt = Arc::new(CompressedPacket {
                                                                    kind: slot.pkt.kind,
                                                                    pts_ms: slot.pkt.pts_ms,
                                                                    pts: slot.pkt.pts,
                                                                    dts: slot.pkt.dts,
                                                                    duration: slot.pkt.duration,
                                                                    is_keyframe: slot.pkt.is_keyframe,
                                                                    data: Bytes::new(),
                                                                    stems: None,
                                                                });
                                                                spilled_any = true;
                                                            }
                                                        }
                                                    }
                                                    if spilled_any {
                                                        total_freed = total_freed
                                                            .saturating_add(seg.resident_bytes);
                                                        seg.resident_bytes = 0;
                                                        seg.spilled = true;
                                                        seg.spill_span = span;
                                                    }
                                                }
                                            }
                                            Self::clear_spill_pending(&mut lane, &req_ids);
                                            if total_freed > 0 {
                                                lane.resident_bytes = lane
                                                    .resident_bytes
                                                    .saturating_sub(total_freed);
                                            }
                                            v_bytes_arc
                                                .store(lane.resident_bytes, Ordering::Release);
                                        }
                                    }
                                } else {
                                    let mut lane = lane_arc.lock();
                                    Self::clear_spill_pending(&mut lane, &req_ids);
                                }
                            }
                        }
                    }
                    let post_epoch = epoch_arc.load(Ordering::Acquire);
                    if post_epoch > cur_epoch {
                        if let Some(ref mut sp) = spill_file {
                            sp.reset();
                        }
                        cur_epoch = post_epoch;
                    }
                }
            });
        if spawned.is_ok() {
            *guard = Some(tx.clone());
            Some(tx)
        } else {
            None
        }
    }

    fn send_spill_reset(&self, epoch: u64) {
        if let Some(ref tx) = *self.spill_tx.lock() {
            let _ = tx.try_send(SpillCommand::Reset { epoch });
        }
    }

    pub fn push_video(&self, ts_ms: u64, packet: Arc<CompressedPacket>) {
        self.push_video_with_codec(ts_ms, packet, None);
    }

    pub fn push_video_with_codec(
        &self,
        ts_ms: u64,
        packet: Arc<CompressedPacket>,
        codec_info: Option<super::encoder::CodecContextInfo>,
    ) {
        let probe_t0 = super::diag::HitchProbe::begin_qpc();
        let p_len = packet.data.len();
        let max_dur = self.max_duration_ms.load(Ordering::Acquire);
        let v_byte_limit = self.max_video_bytes.load(Ordering::Acquire);
        let ctx = self.active_context();
        let mut disc_log: Option<String> = None;
        let mut cap_log: Option<String> = None;
        let mut had_disc = false;

        let mut lane = self.video_lane.lock();

        if let Some(last_slot) = lane.segments.back().and_then(|s| s.slots.back()) {
            let last_ts = last_slot.ts_ms;
            if last_ts.saturating_sub(ts_ms) > DISCONTINUITY_MS {
                let mut ag = self.audio_items.lock();
                lane.segments.clear();
                lane.total_packets = 0;
                lane.resident_bytes = 0;
                lane.total_bytes = 0;
                lane.generation = lane.generation.wrapping_add(1);
                self.spill_gen.store(lane.generation, Ordering::Release);
                had_disc = true;
                ag.items.clear();
                ag.items.shrink_to(64);
                ag.bytes = 0;
                self.video_bytes.store(0, Ordering::Release);
                self.audio_bytes.store(0, Ordering::Release);
                drop(ag);
                if try_rate_limit(&LAST_DISCONTINUITY_LOG_MS, 2_000) {
                    disc_log = Some(format!(
                        "lane=video last_ts_ms={} incoming_ts_ms={}",
                        last_ts, ts_ms
                    ));
                }
            }
        }

        let (safe_ts, safe_pts_90k) = if let Some(last_slot) =
            lane.segments.back().and_then(|s| s.slots.back())
        {
            let last_ts = last_slot.ts_ms;
            let last_pkt = &last_slot.pkt;
            let st = ts_ms.max(last_ts.saturating_add(1));
            let raw_90k = if packet.pts >= (packet.pts_ms as i64) * 45 && packet.pts > 0 {
                packet.pts
            } else {
                (st as i64) * 90
            };
            let last_90k = if last_pkt.pts >= (last_pkt.pts_ms as i64) * 45 && last_pkt.pts > 0 {
                last_pkt.pts
            } else {
                (last_ts as i64) * 90
            };
            (st, raw_90k.max(last_90k.saturating_add(1)))
        } else {
            let raw_90k = if packet.pts >= (packet.pts_ms as i64) * 45 && packet.pts > 0 {
                packet.pts
            } else {
                (ts_ms as i64) * 90
            };
            (ts_ms, raw_90k)
        };

        let pkt = if safe_ts != packet.pts_ms || safe_pts_90k != packet.pts {
            let pts_dts_offset = packet.pts.saturating_sub(packet.dts).max(0);
            let new_dts = safe_pts_90k
                .saturating_sub(pts_dts_offset)
                .min(safe_pts_90k);
            Arc::new(CompressedPacket {
                kind: packet.kind,
                pts_ms: safe_ts,
                pts: safe_pts_90k,
                dts: new_dts,
                duration: packet.duration,
                is_keyframe: packet.is_keyframe,
                data: packet.data.clone(),
                stems: packet.stems.clone(),
            })
        } else {
            packet
        };

        let start_new_seg = lane.segments.is_empty()
            || (pkt.is_keyframe
                && lane
                    .segments
                    .back()
                    .map_or(false, |s| !s.slots.is_empty()));
        if start_new_seg {
            let seg_id = lane.next_seg_id;
            lane.next_seg_id = lane.next_seg_id.wrapping_add(1);
            lane.segments.push_back(GopSegment {
                id: seg_id,
                start_ms: safe_ts,
                end_ms: safe_ts,
                slots: VecDeque::with_capacity(64),
                resident_bytes: 0,
                total_bytes: 0,
                spilled: false,
                spill_pending: false,
                spill_span: None,
                pin_count: Arc::new(AtomicUsize::new(0)),
                codec_info,
            });
        } else if let Some(ref info) = codec_info {
            if let Some(seg) = lane.segments.back_mut() {
                if seg.codec_info.is_none() {
                    seg.codec_info = Some(info.clone());
                }
            }
        }
        if let Some(seg) = lane.segments.back_mut() {
            seg.end_ms = safe_ts;
            seg.resident_bytes = seg.resident_bytes.saturating_add(p_len);
            seg.total_bytes = seg.total_bytes.saturating_add(p_len);
            seg.slots.push_back(VideoSlot {
                ts_ms: safe_ts,
                ctx,
                pkt,
                payload_len: p_len,
                spill: None,
            });
        }
        lane.total_packets = lane.total_packets.saturating_add(1);
        lane.resident_bytes = lane.resident_bytes.saturating_add(p_len);
        lane.total_bytes = lane.total_bytes.saturating_add(p_len);

        let effective_keep_ms = max_dur.max(KEYFRAME_LOOKBACK_MS);
        let cutoff = safe_ts.saturating_sub(effective_keep_ms + KEYFRAME_LOOKBACK_MS);
        while lane.segments.len() > 1 {
            let Some(front) = lane.segments.front() else {
                break;
            };
            if front.pin_count.load(Ordering::Acquire) > 0 {
                break;
            }
            let by_age = front.end_ms < cutoff;
            let by_cap = lane.total_bytes > v_byte_limit;
            if by_age || by_cap {
                if !by_age && by_cap && cap_log.is_none() {
                    let age_ms = safe_ts.saturating_sub(front.start_ms);
                    if age_ms < max_dur && try_rate_limit(&LAST_CAP_HIT_LOG_MS, 10_000) {
                        cap_log = Some(format!(
                            "lane=video current_bytes={} cap={} oldest_age_ms={}",
                            lane.total_bytes, v_byte_limit, age_ms
                        ));
                    }
                }
                if let Some(evicted) = lane.segments.pop_front() {
                    lane.total_packets = lane.total_packets.saturating_sub(evicted.slots.len());
                    lane.resident_bytes = lane.resident_bytes.saturating_sub(evicted.resident_bytes);
                    lane.total_bytes = lane.total_bytes.saturating_sub(evicted.total_bytes);
                }
            } else {
                break;
            }
        }
        if lane.segments.len() == 1 && lane.segments[0].pin_count.load(Ordering::Acquire) == 0 {
            let mut removed_spilled = false;
            while lane.segments[0].slots.len() > 1 {
                let oldest_ts = lane.segments[0].slots[0].ts_ms;
                let by_age = oldest_ts < cutoff;
                let by_cap = lane.total_bytes > v_byte_limit;
                if by_age || by_cap {
                    let Some(removed) = lane.segments[0].slots.pop_front() else { break; };
                    let rlen = removed.payload_len;
                    lane.segments[0].total_bytes = lane.segments[0].total_bytes.saturating_sub(rlen);
                    lane.total_bytes = lane.total_bytes.saturating_sub(rlen);
                    if removed.spill.is_none() {
                        lane.segments[0].resident_bytes = lane.segments[0].resident_bytes.saturating_sub(rlen);
                        lane.resident_bytes = lane.resident_bytes.saturating_sub(rlen);
                    } else {
                        removed_spilled = true;
                    }
                    lane.total_packets = lane.total_packets.saturating_sub(1);
                    if let Some(first) = lane.segments[0].slots.front() {
                        lane.segments[0].start_ms = first.ts_ms;
                    }
                } else {
                    break;
                }
            }
            if removed_spilled {
                let mut new_span: Option<(u64, u64)> = None;
                for sl in &lane.segments[0].slots {
                    if let Some((off, len)) = sl.spill {
                        let end = off.saturating_add(len as u64);
                        new_span = Some(match new_span {
                            Some((lo, hi)) => (lo.min(off), hi.max(end)),
                            None => (off, end),
                        });
                    }
                }
                lane.segments[0].spill_span = new_span;
                if new_span.is_none() {
                    lane.segments[0].spilled = false;
                }
            }
        }

        let need_reset = had_disc
            || (lane.spill_dirty
                && lane.segments.iter().all(|s| !s.spilled && !s.spill_pending));
        let reset_epoch = if need_reset && (lane.spill_path.is_some() || lane.spill_dirty) {
            lane.spill_epoch = lane.spill_epoch.wrapping_add(1);
            lane.spill_dirty = false;
            self.spill_epoch.store(lane.spill_epoch, Ordering::Release);
            Some(lane.spill_epoch)
        } else {
            if need_reset {
                lane.spill_dirty = false;
            }
            None
        };

        let mut spill_job = None;
        if start_new_seg {
            spill_job = Self::collect_cold_segments_for_spill(
                &mut lane,
                self.resident_budget_bytes,
            );
        }

        self.video_bytes.store(lane.resident_bytes, Ordering::Release);
        drop(lane);

        self.last_video_pts_ms.store(safe_ts, Ordering::Release);
        if self.watermark_waiters.load(Ordering::Acquire) > 0 {
            let mut wm = self.watermark_state.0.lock();
            if safe_ts > *wm {
                *wm = safe_ts;
            }
            self.watermark_state.1.notify_all();
        }

        if let Some(epoch) = reset_epoch {
            self.send_spill_reset(epoch);
        }
        if let Some((generation, epoch, segs)) = spill_job {
            let failed_ids: Option<Vec<u64>> = match self.ensure_spill_worker() {
                Some(tx) => match tx.try_send(SpillCommand::Write {
                    generation,
                    epoch,
                    segs,
                }) {
                    Ok(()) => None,
                    Err(err) => match err.into_inner() {
                        SpillCommand::Write { segs, .. } => {
                            Some(segs.into_iter().map(|(id, _)| id).collect())
                        }
                        SpillCommand::Reset { .. } => None,
                    },
                },
                None => Some(segs.into_iter().map(|(id, _)| id).collect()),
            };
            if let Some(ids) = failed_ids {
                let mut lane = self.video_lane.lock();
                Self::clear_spill_pending(&mut lane, &ids);
            }
        }

        if let Some(msg) = disc_log {
            super::diag::log_line("RING_DISCONTINUITY", &msg);
        }
        if let Some(msg) = cap_log {
            super::diag::log_line("RING_CAP_HIT", &msg);
        }
        super::diag::HitchProbe::record_ring_push(probe_t0);
        super::diag::record_ring_buffer_bytes(self.total_byte_footprint());
    }

    pub fn push_audio(&self, ts_ms: u64, packet: Arc<CompressedPacket>) {
        let probe_t0 = super::diag::HitchProbe::begin_qpc();
        let p_len = packet.byte_footprint();
        let max_dur = self.max_duration_ms.load(Ordering::Acquire);
        let a_byte_limit = self.max_audio_bytes.load(Ordering::Acquire);
        let ctx = self.active_context();
        let mut disc_log: Option<String> = None;
        let mut cap_log: Option<String> = None;

        let mut guard = self.audio_items.lock();

        if let Some(&(last_ts, _, _)) = guard.items.back() {
            if last_ts.saturating_sub(ts_ms) > DISCONTINUITY_MS {
                guard.items.clear();
                guard.items.shrink_to(64);
                guard.bytes = 0;
                self.audio_bytes.store(0, Ordering::Release);
                if try_rate_limit(&LAST_DISCONTINUITY_LOG_MS, 2_000) {
                    disc_log = Some(format!(
                        "lane=audio last_ts_ms={} incoming_ts_ms={}",
                        last_ts, ts_ms
                    ));
                }
            }
        }

        let safe_ts = if let Some(&(last_ts, _, _)) = guard.items.back() {
            ts_ms.max(last_ts)
        } else {
            ts_ms
        };

        let pkt = if safe_ts != ts_ms {
            let delta_ms = safe_ts.saturating_sub(ts_ms) as i64;
            let new_pts = packet.pts.saturating_add(delta_ms.saturating_mul(48));
            let pts_dts_offset = packet.pts.saturating_sub(packet.dts).max(0);
            let new_dts = new_pts.saturating_sub(pts_dts_offset).min(new_pts);
            Arc::new(CompressedPacket {
                kind: packet.kind,
                pts_ms: safe_ts,
                pts: new_pts,
                dts: new_dts,
                duration: packet.duration,
                is_keyframe: packet.is_keyframe,
                data: packet.data.clone(),
                stems: packet.stems.clone(),
            })
        } else if ts_ms != packet.pts_ms {
            Arc::new(CompressedPacket {
                kind: packet.kind,
                pts_ms: safe_ts,
                pts: packet.pts,
                dts: packet.dts,
                duration: packet.duration,
                is_keyframe: packet.is_keyframe,
                data: packet.data.clone(),
                stems: packet.stems.clone(),
            })
        } else {
            packet
        };

        guard.items.push_back((safe_ts, ctx, pkt));
        guard.bytes = guard.bytes.saturating_add(p_len);

        if let Some(&(newest_ts, _, _)) = guard.items.back() {
            let effective_keep_ms = max_dur.max(KEYFRAME_LOOKBACK_MS);
            let cutoff = newest_ts.saturating_sub(effective_keep_ms + KEYFRAME_LOOKBACK_MS);
            while guard.items.len() > 1 {
                let Some(&(oldest_ts, _, ref p)) = guard.items.front() else {
                    break;
                };
                let by_age = oldest_ts < cutoff;
                let by_cap = guard.bytes > a_byte_limit;
                if by_age || by_cap {
                    if !by_age && by_cap && cap_log.is_none() {
                        let age_ms = newest_ts.saturating_sub(oldest_ts);
                        if age_ms < max_dur && try_rate_limit(&LAST_CAP_HIT_LOG_MS, 10_000) {
                            cap_log = Some(format!(
                                "lane=audio current_bytes={} cap={} oldest_age_ms={}",
                                guard.bytes, a_byte_limit, age_ms
                            ));
                        }
                    }
                    let evict_len = p.byte_footprint();
                    guard.bytes = guard.bytes.saturating_sub(evict_len);
                    guard.items.pop_front();
                } else {
                    break;
                }
            }
        }
        self.audio_bytes.store(guard.bytes, Ordering::Release);
        drop(guard);

        if let Some(msg) = disc_log {
            super::diag::log_line("RING_DISCONTINUITY", &msg);
        }
        if let Some(msg) = cap_log {
            super::diag::log_line("RING_CAP_HIT", &msg);
        }
        super::diag::HitchProbe::record_ring_push(probe_t0);
        super::diag::record_ring_buffer_bytes(self.total_byte_footprint());
    }

    pub fn last_video_pts_ms(&self) -> u64 {
        self.last_video_pts_ms.load(Ordering::Acquire)
    }

    pub fn pause_offset_ms(&self) -> u64 {
        self.pause_offset_ms.load(Ordering::Acquire)
    }

    pub fn set_pause_offset_ms(&self, ms: u64) {
        self.pause_offset_ms.store(ms, Ordering::Release);
    }

    pub fn wait_for_video_pts(&self, target_pts_ms: u64, timeout: Duration) -> bool {
        if self.last_video_pts_ms.load(Ordering::Acquire) >= target_pts_ms {
            return true;
        }
        struct WaiterGuard<'a>(&'a AtomicUsize);
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        self.watermark_waiters.fetch_add(1, Ordering::AcqRel);
        let _guard = WaiterGuard(&self.watermark_waiters);
        let deadline = std::time::Instant::now() + timeout;
        let mut wm = self.watermark_state.0.lock();
        let current = self.last_video_pts_ms.load(Ordering::Acquire);
        if current > *wm {
            *wm = current;
        }
        while *wm < target_pts_ms {
            let res = self.watermark_state.1.wait_until(&mut wm, deadline);
            if *wm >= target_pts_ms {
                return true;
            }
            if res.timed_out() {
                return false;
            }
        }
        true
    }

    pub fn effective_retention_ms(&self) -> u64 {
        self.max_duration_ms.load(Ordering::Acquire)
    }

    pub fn pinned_segment_count(&self) -> usize {
        let lane = self.video_lane.lock();
        lane.segments
            .iter()
            .filter(|s| s.pin_count.load(Ordering::Acquire) > 0)
            .count()
    }

    pub fn total_pin_refcount(&self) -> usize {
        let lane = self.video_lane.lock();
        lane.segments
            .iter()
            .map(|s| s.pin_count.load(Ordering::Acquire))
            .sum()
    }

    pub fn snapshot_range(&self, start_pts: u64, end_pts: u64) -> ClipSnapshot {
        self.snapshot_range_for_context(start_pts, end_pts, None)
    }

    pub fn snapshot_range_for_context(
        &self,
        start_pts: u64,
        end_pts: u64,
        target_ctx: Option<CaptureContext>,
    ) -> ClipSnapshot {
        let lock_t0 = super::diag::HitchProbe::begin_qpc();
        let effective_end = if end_pts == 0 { u64::MAX } else { end_pts };
        let empty_snap = || ClipSnapshot {
            ring: self.clone(),
            gops: Vec::new(),
            audio_packets: Vec::new(),
            start_pts_ms: start_pts,
            end_pts_ms: effective_end,
            spill_path: None,
            target_ctx,
            codec_info: None,
        };
        let (gops, spill_path, actual_start_ms, actual_end_ms, snap_codec, req_start_ms) = {
            let lane = self.video_lane.lock();
            if lane.segments.is_empty() {
                drop(lane);
                super::diag::HitchProbe::record_snapshot_lock(lock_t0);
                return empty_snap();
            }
            let oldest_ms = lane.segments.front().map(|s| s.start_ms).unwrap_or(0);
            let newest_ms = lane.segments.back().map(|s| s.end_ms).unwrap_or(0);
            let budget_ret = self.budget_retention_ms.load(Ordering::Acquire);
            let mut req_start = start_pts.max(oldest_ms);
            if budget_ret > 0 {
                req_start = req_start.max(newest_ms.saturating_sub(budget_ret));
            }
            if effective_end < req_start {
                drop(lane);
                super::diag::HitchProbe::record_snapshot_lock(lock_t0);
                return empty_snap();
            }
            let seg_matches = |s: &GopSegment| {
                s.slots.front().is_some_and(|sl| {
                    sl.pkt.is_keyframe && target_ctx.map_or(true, |cf| sl.ctx == cf)
                })
            };
            let start_idx_opt = lane
                .segments
                .iter()
                .rposition(|s| s.start_ms <= req_start && s.end_ms >= req_start && seg_matches(s))
                .or_else(|| {
                    lane.segments
                        .iter()
                        .position(|s| s.start_ms >= req_start && s.start_ms <= effective_end && seg_matches(s))
                });
            let Some(start_idx) = start_idx_opt else {
                drop(lane);
                super::diag::HitchProbe::record_snapshot_lock(lock_t0);
                return empty_snap();
            };
            let mut expected_codec = lane.segments[start_idx].codec_info.clone();
            let mut pinned = Vec::with_capacity(lane.segments.len().saturating_sub(start_idx));
            let v_end_limit = if effective_end == u64::MAX {
                u64::MAX
            } else {
                effective_end.saturating_add(34)
            };
            for seg in lane.segments.iter().skip(start_idx) {
                if seg.start_ms > v_end_limit {
                    break;
                }
                if target_ctx.is_some() && !seg_matches(seg) {
                    break;
                }
                match (&expected_codec, &seg.codec_info) {
                    (Some(ref c0), Some(ref c1)) if c0 != c1 => break,
                    (None, Some(ref c1)) => expected_codec = Some(c1.clone()),
                    _ => {}
                }
                seg.pin_count.fetch_add(1, Ordering::AcqRel);
                pinned.push(GopPinGuard {
                    seg_id: seg.id,
                    start_ms: seg.start_ms,
                    end_ms: seg.end_ms,
                    pin_count: Arc::clone(&seg.pin_count),
                });
            }
            let first_ms = pinned.first().map(|g| g.start_ms).unwrap_or(req_start);
            let last_ms = pinned
                .last()
                .map(|g| g.end_ms.min(v_end_limit))
                .unwrap_or(first_ms);
            (pinned, lane.spill_path.clone(), first_ms, last_ms, expected_codec, req_start)
        };

        let audio_packets = if gops.is_empty() {
            Vec::new()
        } else {
            let a_min = actual_start_ms.saturating_sub(22);
            let a_max = actual_end_ms.saturating_add(200);
            let a_guard = self.audio_items.lock();
            let a_start = a_guard.items.partition_point(|(ts, _, _)| *ts < a_min);
            let mut out = Vec::new();
            for (ts, _, pkt) in a_guard.items.iter().skip(a_start) {
                if *ts > a_max {
                    break;
                }
                out.push(Arc::clone(pkt));
            }
            out
        };
        super::diag::HitchProbe::record_snapshot_lock(lock_t0);

        ClipSnapshot {
            ring: self.clone(),
            gops,
            audio_packets,
            start_pts_ms: req_start_ms,
            end_pts_ms: effective_end,
            spill_path,
            target_ctx,
            codec_info: snap_codec,
        }
    }

    pub fn snapshot(&self) -> (Vec<Arc<CompressedPacket>>, Vec<Arc<CompressedPacket>>) {
        let max_dur = self.max_duration_ms.load(Ordering::Acquire);
        let newest = self
            .video_lane
            .lock()
            .segments
            .back()
            .map(|s| s.end_ms)
            .unwrap_or(0);
        let since = newest.saturating_sub(max_dur);
        self.snapshot_since(Some(since))
    }

    fn clone_raw_ranges_o1(
        &self,
        since_ms: Option<u64>,
    ) -> (Vec<RawPacketEntry>, Vec<RawPacketEntry>, u64) {
        let max_dur = self.max_duration_ms.load(Ordering::Acquire);
        let effective_keep_ms = max_dur.max(KEYFRAME_LOOKBACK_MS);

        let lock_t0 = super::diag::HitchProbe::begin_qpc();
        let (pending_v, spill_path, min_ts, lookback_ts, has_spilled) = {
            let v_lane = self.video_lane.lock();
            if v_lane.segments.is_empty() {
                drop(v_lane);
                super::diag::HitchProbe::record_snapshot_lock(lock_t0);
                return (Vec::new(), Vec::new(), 0);
            }
            let newest = v_lane.segments.back().map(|s| s.end_ms).unwrap_or(0);
            let min_ts = since_ms
                .map(|s| s.max(newest.saturating_sub(effective_keep_ms)))
                .unwrap_or_else(|| newest.saturating_sub(max_dur));
            let lookback_ts = min_ts.saturating_sub(KEYFRAME_LOOKBACK_MS);

            let mut pending = Vec::with_capacity(v_lane.total_packets.min(4096));
            let mut any_spilled = false;
            for seg in v_lane.segments.iter() {
                if seg.end_ms < lookback_ts {
                    continue;
                }
                for slot in &seg.slots {
                    if slot.ts_ms < lookback_ts {
                        continue;
                    }
                    if slot.spill.is_some() {
                        any_spilled = true;
                    }
                    pending.push((slot.ts_ms, slot.ctx, Arc::clone(&slot.pkt), slot.spill));
                }
            }
            (pending, v_lane.spill_path.clone(), min_ts, lookback_ts, any_spilled)
        };

        let a_vec = {
            let a_guard = self.audio_items.lock();
            let a_start = a_guard.items.partition_point(|(ts, _, _)| *ts < lookback_ts);
            let mut out = Vec::with_capacity(a_guard.items.len().saturating_sub(a_start));
            for item in a_guard.items.iter().skip(a_start) {
                out.push((item.0, item.1, Arc::clone(&item.2)));
            }
            out
        };
        super::diag::HitchProbe::record_snapshot_lock(lock_t0);

        let mut reader_file = if has_spilled {
            spill_path.as_ref().and_then(|p| File::open(p).ok())
        } else {
            None
        };

        let mut v_vec = Vec::with_capacity(pending_v.len());
        for (ts_ms, ctx, pkt, spill_loc) in pending_v {
            if let Some((off, len)) = spill_loc {
                if let Some(ref mut rf) = reader_file {
                    let mut buf = vec![0u8; len as usize];
                    match rf.seek(SeekFrom::Start(off)).and_then(|_| rf.read_exact(&mut buf)) {
                        Ok(()) => {
                            v_vec.push((
                                ts_ms,
                                ctx,
                                Arc::new(CompressedPacket {
                                    kind: pkt.kind,
                                    pts_ms: pkt.pts_ms,
                                    pts: pkt.pts,
                                    dts: pkt.dts,
                                    duration: pkt.duration,
                                    is_keyframe: pkt.is_keyframe,
                                    data: Bytes::from(buf),
                                    stems: None,
                                }),
                            ));
                        }
                        Err(e) => {
                            super::diag::log_line(
                                "RING_SPILL_READ_ERR",
                                &format!("clone_raw_ranges_o1 read failed offset={off} len={len}: {e}"),
                            );
                        }
                    }
                }
            } else {
                v_vec.push((ts_ms, ctx, pkt));
            }
        }

        (v_vec, a_vec, min_ts)
    }

    pub fn snapshot_since(
        &self,
        since_ms: Option<u64>,
    ) -> (Vec<Arc<CompressedPacket>>, Vec<Arc<CompressedPacket>>) {
        let (v_raw, a_raw, min_ts) = self.clone_raw_ranges_o1(since_ms);
        if v_raw.is_empty() {
            return (Vec::new(), Vec::new());
        }

        let had_data_at_start = v_raw.first().is_some_and(|(ts, _, _)| *ts <= min_ts);

        let Some(first_key_idx) = v_raw
            .iter()
            .rposition(|(ts, _, p)| *ts <= min_ts && p.is_keyframe)
            .or_else(|| v_raw.iter().position(|(ts, _, p)| *ts >= min_ts && p.is_keyframe))
            .or_else(|| v_raw.iter().position(|(_, _, p)| p.is_keyframe))
        else {
            return (Vec::new(), Vec::new());
        };

        let mut video_slice: Vec<Arc<CompressedPacket>> = v_raw
            .into_iter()
            .skip(first_key_idx)
            .map(|(_, _, p)| p)
            .collect();

        let mut last_gap_idx: Option<usize> = None;
        for i in 1..video_slice.len() {
            if video_slice[i]
                .pts_ms
                .saturating_sub(video_slice[i - 1].pts_ms)
                > MAX_VIDEO_GAP_MS
            {
                last_gap_idx = Some(i);
            }
        }
        if let Some(gap_i) = last_gap_idx {
            if try_rate_limit(&LAST_VIDEO_GAP_LOG_MS, 5_000) {
                super::diag::log_line(
                    "RING_VIDEO_GAP",
                    &format!(
                        "gap_ms={} prev_ms={} next_ms={}",
                        video_slice[gap_i]
                            .pts_ms
                            .saturating_sub(video_slice[gap_i - 1].pts_ms),
                        video_slice[gap_i - 1].pts_ms,
                        video_slice[gap_i].pts_ms
                    ),
                );
            }
            let Some(new_key_rel) = video_slice[gap_i..].iter().position(|p| p.is_keyframe)
            else {
                return (Vec::new(), Vec::new());
            };
            video_slice = video_slice.split_off(gap_i + new_key_rel);
        }

        let start_pts = video_slice.first().map(|p| p.pts_ms).unwrap_or(min_ts);
        if had_data_at_start
            && start_pts > min_ts
            && try_rate_limit(&LAST_LATE_KEYFRAME_LOG_MS, 5_000)
        {
            super::diag::log_line(
                "RING_LATE_KEYFRAME",
                &format!(
                    "requested_ms={} actual_keyframe_ms={} delay_ms={}",
                    min_ts,
                    start_pts,
                    start_pts.saturating_sub(min_ts)
                ),
            );
        }
        let end_pts = video_slice.last().map(|p| p.pts_ms).unwrap_or(u64::MAX);

        let audio_slice: Vec<Arc<CompressedPacket>> = a_raw
            .into_iter()
            .filter(|(ts, _, _)| {
                *ts >= start_pts.saturating_sub(500)
                    && (end_pts == u64::MAX || *ts <= end_pts.saturating_add(200))
            })
            .map(|(_, _, p)| p)
            .collect();

        (video_slice, audio_slice)
    }

    fn snapshot_context_since(
        &self,
        since_ms: Option<u64>,
        end_ms: Option<u64>,
        target_ctx: CaptureContext,
    ) -> (Vec<Arc<CompressedPacket>>, Vec<Arc<CompressedPacket>>) {
        let (v_raw, a_raw, min_ts) = self.clone_raw_ranges_o1(since_ms);
        if v_raw.is_empty() {
            return (Vec::new(), Vec::new());
        }

        let v_end_limit = end_ms.map(|e| e.saturating_add(34));
        let a_end_limit = end_ms.map(|e| e.saturating_add(200));

        let has_ctx_in_window = v_raw.iter().any(|(ts, ctx, _)| {
            *ts >= min_ts && v_end_limit.is_none_or(|lim| *ts <= lim) && *ctx == target_ctx
        });
        if !has_ctx_in_window {
            return (Vec::new(), Vec::new());
        }

        let first_ctx_in_window_idx = v_raw
            .iter()
            .position(|(ts, ctx, _)| {
                *ts >= min_ts
                    && v_end_limit.is_none_or(|lim| *ts <= lim)
                    && *ctx == target_ctx
            })
            .unwrap_or(0);

        let mut gop_start_idx = None;
        for idx in (0..=first_ctx_in_window_idx).rev() {
            let (_, ctx, ref p) = v_raw[idx];
            if ctx != target_ctx {
                break;
            }
            if p.is_keyframe {
                gop_start_idx = Some(idx);
                break;
            }
        }

        let start_idx = gop_start_idx.or_else(|| {
            v_raw.iter().position(|(ts, ctx, p)| {
                *ts >= min_ts
                    && v_end_limit.is_none_or(|lim| *ts <= lim)
                    && *ctx == target_ctx
                    && p.is_keyframe
            })
        });

        let Some(first_idx) = start_idx else {
            return (Vec::new(), Vec::new());
        };

        let mut ranges: Vec<(u64, u64, u64)> = Vec::new();
        let mut video_slice = Vec::new();
        let mut in_gop = false;
        let mut seg_start: Option<u64> = None;
        let mut seg_end: u64 = 0;
        let mut excised_gap_ms: u64 = 0;

        for &(ts, ctx, ref pkt) in v_raw.iter().skip(first_idx) {
            if let Some(lim) = v_end_limit {
                if ts > lim {
                    break;
                }
            }
            if ctx == target_ctx && in_gop && ts.saturating_sub(seg_end) > MAX_VIDEO_GAP_MS {
                in_gop = false;
                if let Some(s) = seg_start.take() {
                    ranges.push((s, seg_end, excised_gap_ms));
                }
            }
            if ctx == target_ctx {
                if !in_gop {
                    if pkt.is_keyframe {
                        if let Some(&(_, prev_end, _)) = ranges.last() {
                            let gap = ts.saturating_sub(prev_end.saturating_add(16));
                            excised_gap_ms = excised_gap_ms.saturating_add(gap);
                        }
                        in_gop = true;
                        seg_start = Some(ts);
                        seg_end = ts;
                    } else {
                        continue;
                    }
                } else {
                    seg_end = ts;
                }
                if excised_gap_ms == 0 {
                    video_slice.push(Arc::clone(pkt));
                } else {
                    let rebased_ms = pkt.pts_ms.saturating_sub(excised_gap_ms);
                    let gap_90k = (excised_gap_ms as i64).saturating_mul(90);
                    let rebased_pts = pkt.pts.saturating_sub(gap_90k);
                    let rebased_dts = pkt.dts.saturating_sub(gap_90k).min(rebased_pts);
                    video_slice.push(Arc::new(CompressedPacket {
                        kind: pkt.kind,
                        pts_ms: rebased_ms,
                        pts: rebased_pts,
                        dts: rebased_dts,
                        duration: pkt.duration,
                        is_keyframe: pkt.is_keyframe,
                        data: pkt.data.clone(),
                        stems: pkt.stems.clone(),
                    }));
                }
            } else if in_gop {
                in_gop = false;
                if let Some(s) = seg_start.take() {
                    ranges.push((s, seg_end, excised_gap_ms));
                }
            }
        }
        if let Some(s) = seg_start.take() {
            ranges.push((s, seg_end, excised_gap_ms));
        }

        if video_slice.is_empty() {
            return (Vec::new(), Vec::new());
        }

        let mut matched: Vec<Arc<CompressedPacket>> = Vec::new();
        for &(ts, _, ref pkt) in a_raw.iter() {
            if let Some(lim) = a_end_limit {
                if ts > lim {
                    continue;
                }
            }
            if let Some(&(_, _, gap_ms)) = ranges
                .iter()
                .find(|&&(s, e, _)| ts >= s.saturating_sub(50) && ts <= e.saturating_add(50))
            {
                if gap_ms == 0 {
                    matched.push(Arc::clone(pkt));
                } else {
                    let rebased_ms = pkt.pts_ms.saturating_sub(gap_ms);
                    let gap_48k = (gap_ms as i64).saturating_mul(48);
                    let rebased_pts = pkt.pts.saturating_sub(gap_48k);
                    let rebased_dts = pkt.dts.saturating_sub(gap_48k).min(rebased_pts);
                    matched.push(Arc::new(CompressedPacket {
                        kind: pkt.kind,
                        pts_ms: rebased_ms,
                        pts: rebased_pts,
                        dts: rebased_dts,
                        duration: pkt.duration,
                        is_keyframe: pkt.is_keyframe,
                        data: pkt.data.clone(),
                        stems: pkt.stems.clone(),
                    }));
                }
            }
        }

        if matched.is_empty() {
            for (ts, _, pkt) in a_raw {
                if let Some(lim) = a_end_limit {
                    if ts > lim {
                        continue;
                    }
                }
                if let Some(&(_, _, gap_ms)) = ranges.iter().find(|&&(s, e, _)| {
                    ts >= s.saturating_sub(350) && ts <= e.saturating_add(350)
                }) {
                    if gap_ms == 0 {
                        matched.push(pkt);
                    } else {
                        let rebased_ms = pkt.pts_ms.saturating_sub(gap_ms);
                        let gap_48k = (gap_ms as i64).saturating_mul(48);
                        let rebased_pts = pkt.pts.saturating_sub(gap_48k);
                        let rebased_dts = pkt.dts.saturating_sub(gap_48k).min(rebased_pts);
                        matched.push(Arc::new(CompressedPacket {
                            kind: pkt.kind,
                            pts_ms: rebased_ms,
                            pts: rebased_pts,
                            dts: rebased_dts,
                            duration: pkt.duration,
                            is_keyframe: pkt.is_keyframe,
                            data: pkt.data.clone(),
                            stems: pkt.stems.clone(),
                        }));
                    }
                }
            }
        }

        (video_slice, matched)
    }

    pub fn snapshot_game_only_since(
        &self,
        since_ms: Option<u64>,
    ) -> (Vec<Arc<CompressedPacket>>, Vec<Arc<CompressedPacket>>) {
        self.snapshot_context_since(since_ms, None, CaptureContext::Game)
    }

    pub fn snapshot_window(
        &self,
        start_ms: u64,
        end_ms: u64,
        game_only: bool,
    ) -> (Vec<Arc<CompressedPacket>>, Vec<Arc<CompressedPacket>>) {
        let opt_end = if end_ms == 0 || end_ms == u64::MAX {
            None
        } else {
            Some(end_ms)
        };
        if game_only {
            return self.snapshot_context_since(Some(start_ms), opt_end, CaptureContext::Game);
        }
        let (base_v, base_a) = self.snapshot_since(Some(start_ms));
        let Some(e) = opt_end else {
            return (base_v, base_a);
        };
        let filtered_v: Vec<Arc<CompressedPacket>> = base_v
            .into_iter()
            .filter(|p| p.pts_ms <= e.saturating_add(34))
            .collect();
        let filtered_a: Vec<Arc<CompressedPacket>> = base_a
            .into_iter()
            .filter(|p| p.pts_ms <= e.saturating_add(200))
            .collect();
        (filtered_v, filtered_a)
    }

    pub fn snapshot_smart_manual(
        &self,
        since_ms: Option<u64>,
    ) -> (Vec<Arc<CompressedPacket>>, Vec<Arc<CompressedPacket>>, CaptureContext) {
        let current_ctx = self.active_context();
        let (v, a) = self.snapshot_context_since(since_ms, None, current_ctx);
        if !v.is_empty() {
            return (v, a, current_ctx);
        }
        let (v, a) = self.snapshot_since(since_ms);
        (v, a, current_ctx)
    }

    pub fn len(&self) -> usize {
        self.video_lane.lock().total_packets + self.audio_items.lock().items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn total_byte_footprint(&self) -> usize {
        self.video_bytes
            .load(Ordering::Acquire)
            .saturating_add(self.audio_bytes.load(Ordering::Acquire))
    }

    pub fn clear(&self) {
        let mut reset_epoch = None;
        let total_footprint;
        {
            let mut vl = self.video_lane.lock();
            let mut ag = self.audio_items.lock();
            let mut retained_packets = 0usize;
            let mut retained_resident = 0usize;
            let mut retained_total = 0usize;
            let mut any_spilled = false;
            vl.segments.retain(|seg| {
                if seg.pin_count.load(Ordering::Acquire) > 0 {
                    retained_packets = retained_packets.saturating_add(seg.slots.len());
                    retained_resident = retained_resident.saturating_add(seg.resident_bytes);
                    retained_total = retained_total.saturating_add(seg.total_bytes);
                    any_spilled |= seg.spilled || seg.spill_pending;
                    true
                } else {
                    false
                }
            });
            vl.total_packets = retained_packets;
            vl.resident_bytes = retained_resident;
            vl.total_bytes = retained_total;
            vl.generation = vl.generation.wrapping_add(1);
            self.spill_gen.store(vl.generation, Ordering::Release);
            if !any_spilled && (vl.spill_path.is_some() || vl.spill_dirty) {
                vl.spill_epoch = vl.spill_epoch.wrapping_add(1);
                vl.spill_dirty = false;
                self.spill_epoch.store(vl.spill_epoch, Ordering::Release);
                reset_epoch = Some(vl.spill_epoch);
            }
            if retained_packets == 0 {
                ag.items.clear();
                ag.items.shrink_to(64);
                ag.bytes = 0;
                self.pause_offset_ms.store(0, Ordering::Release);
            }
            self.video_bytes.store(retained_resident, Ordering::Release);
            self.audio_bytes.store(ag.bytes, Ordering::Release);
            total_footprint = retained_resident.saturating_add(ag.bytes);
        }
        if let Some(epoch) = reset_epoch {
            self.send_spill_reset(epoch);
        }
        super::diag::record_ring_buffer_bytes(total_footprint);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn make_video(ts_ms: u64, keyframe: bool, payload_len: usize) -> Arc<CompressedPacket> {
        let pts = (ts_ms as i64) * 90;
        Arc::new(CompressedPacket {
            kind: PacketKind::Video,
            pts_ms: ts_ms,
            pts,
            dts: pts - 90,
            duration: 1500,
            is_keyframe: keyframe,
            data: Bytes::from(vec![1u8; payload_len]),
            stems: None,
        })
    }

    fn make_audio(ts_ms: u64, payload_len: usize) -> Arc<CompressedPacket> {
        let pts = (ts_ms as i64) * 48;
        Arc::new(CompressedPacket {
            kind: PacketKind::Audio,
            pts_ms: ts_ms,
            pts,
            dts: pts - 48,
            duration: 960,
            is_keyframe: true,
            data: Bytes::from(vec![2u8; payload_len]),
            stems: None,
        })
    }

    #[test]
    fn test_push_audio_pts() {
        let rb = RingBuffer::new(Duration::from_secs(30), 256);
        let pkt = Arc::new(CompressedPacket {
            kind: PacketKind::Audio,
            pts_ms: 950,
            pts: 45_600,
            dts: 45_552,
            duration: 960,
            is_keyframe: true,
            data: Bytes::from(vec![2u8; 32]),
            stems: None,
        });
        rb.push_audio(1000, pkt);
        let ag = rb.audio_items.lock();
        let stored = &ag.items[0].2;
        assert_eq!(stored.pts_ms, 1000);
        assert_eq!(stored.pts, 45_600);
        assert_eq!(stored.dts, 45_552);
    }

    #[test]
    fn test_push_audio_jitter() {
        let rb = RingBuffer::new(Duration::from_secs(30), 256);
        rb.push_audio(1000, make_audio(1000, 32));
        rb.push_audio(900, make_audio(900, 32));
        let ag = rb.audio_items.lock();
        let stored = &ag.items[1].2;
        assert_eq!(stored.pts_ms, 1000);
        assert_eq!(stored.pts, 900 * 48 + 100 * 48);
        assert_eq!(stored.pts - stored.dts, 48);
    }

    #[test]
    fn test_gop_aligned_snapshot_and_spill_reuse() {
        let rb = RingBuffer::new(Duration::from_secs(30), 256);
        rb.set_active_context(CaptureContext::Game);
        for seg in 0..20u64 {
            let base = seg * 1000;
            rb.push_video(base, make_video(base, true, 1024 * 1024));
            rb.push_video(base + 500, make_video(base + 500, false, 512 * 1024));
        }
        assert!(rb.total_byte_footprint() <= hot_video_resident_budget_bytes() + 2 * 1024 * 1024);
        let (v, _) = rb.snapshot_window(4_300, 12_500, true);
        assert!(!v.is_empty());
        assert!(v[0].is_keyframe);
        assert_eq!(v[0].pts_ms, 4_000);
        assert!(v.iter().all(|p| !p.data.is_empty()));
    }

    #[test]
    fn test_concurrent_push_bounds() {
        let rb = RingBuffer::new(Duration::from_secs(5), 256);
        let v_clock = Arc::new(AtomicU64::new(1000));
        let a_clock = Arc::new(AtomicU64::new(1000));
        let mut handles = Vec::new();
        for tidx in 0..4u64 {
            let rb_c = rb.clone();
            let vc = Arc::clone(&v_clock);
            let ac = Arc::clone(&a_clock);
            handles.push(
                thread::Builder::new()
                    .name(format!("clotch-test-ring-{tidx}"))
                    .spawn(move || {
                        for i in 0..500u64 {
                            if i % 2 == 0 {
                                let ts = vc.fetch_add(100, Ordering::Relaxed);
                                rb_c.push_video(ts, make_video(ts, i % 10 == 0, 128));
                            } else {
                                let ts = ac.fetch_add(100, Ordering::Relaxed);
                                rb_c.push_audio(ts, make_audio(ts, 64));
                            }
                        }
                    })
                    .unwrap(),
            );
        }
        for h in handles {
            h.join().unwrap();
        }
        let v_len = rb.video_lane.lock().total_packets;
        let a_len = rb.audio_items.lock().items.len();
        assert!(v_len <= 130);
        assert!(a_len <= 120);
    }

    #[test]
    fn test_pts_discontinuity() {
        let rb = RingBuffer::new(Duration::from_secs(30), 256);
        rb.push_video(1000, make_video(1000, true, 64));
        rb.push_audio(1000, make_audio(1000, 32));
        rb.push_video(900, make_video(900, false, 64));
        let (v, _) = rb.snapshot_since(Some(0));
        assert_eq!(v.len(), 2);
        assert!(v[1].pts_ms > v[0].pts_ms);
        assert_eq!(v[1].pts - v[1].dts, 90);

        rb.push_audio(500, make_audio(500, 32));
        assert_eq!(rb.video_lane.lock().total_packets, 2);
        assert_eq!(rb.audio_items.lock().items.len(), 1);

        rb.push_video(500, make_video(500, true, 64));
        let (v2, a2) = rb.snapshot_since(Some(0));
        assert_eq!(v2.len(), 1);
        assert_eq!(v2[0].pts_ms, 500);
        assert!(a2.is_empty());
    }

    #[test]
    fn test_snapshot_no_keyframe() {
        let rb = RingBuffer::new(Duration::from_secs(30), 256);
        rb.push_video(1000, make_video(1000, false, 64));
        rb.push_video(1033, make_video(1033, false, 64));
        let (v, a) = rb.snapshot_since(Some(1000));
        assert!(v.is_empty());
        assert!(a.is_empty());
    }

    #[test]
    fn test_snapshot_forward_gap() {
        let rb = RingBuffer::new(Duration::from_secs(60), 256);
        rb.push_video(1000, make_video(1000, true, 64));
        rb.push_video(1033, make_video(1033, false, 64));
        rb.push_video(6033, make_video(6033, false, 64));
        rb.push_video(6066, make_video(6066, true, 64));
        rb.push_video(6100, make_video(6100, false, 64));

        let (v, _) = rb.snapshot_since(Some(1000));
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].pts_ms, 6066);
        assert!(v[0].is_keyframe);
        assert_eq!(v[1].pts_ms, 6100);
    }

    #[test]
    fn test_snapshot_window_cuts() {
        let rb = RingBuffer::new(Duration::from_secs(60), 256);
        rb.set_active_context(CaptureContext::Game);
        rb.push_video(1000, make_video(1000, true, 64));
        rb.push_audio(1000, make_audio(1000, 32));
        rb.push_video(1500, make_video(1500, false, 64));
        rb.push_audio(1500, make_audio(1500, 32));
        rb.push_video(3000, make_video(3000, true, 64));
        rb.push_audio(3000, make_audio(3000, 32));

        let (v, a) = rb.snapshot_window(1000, 1600, true);
        assert_eq!(v.len(), 2);
        assert!(v.iter().all(|p| p.pts_ms <= 1634));
        assert_eq!(a.len(), 2);

        let (v_empty, a_empty) = rb.snapshot_window(500, 600, true);
        assert!(v_empty.is_empty());
        assert!(a_empty.is_empty());
    }

    #[test]
    fn test_clone_raw_ranges_does_not_hold_audio_lock_during_spill_read() {
        let rb = RingBuffer::new(Duration::from_secs(300), 512);
        rb.set_active_context(CaptureContext::Game);
        let budget = hot_video_resident_budget_bytes();
        let seg_count = ((budget / (2 * 1024 * 1024)) + 6) as u64;
        for seg in 0..seg_count {
            let base = seg * 1000;
            rb.push_video(base, make_video(base, true, 1024 * 1024));
            rb.push_video(base + 500, make_video(base + 500, false, 1024 * 1024));
            rb.push_audio(base, make_audio(base, 64));
        }

        let wait_deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut spilled_observed = false;
        while std::time::Instant::now() < wait_deadline {
            if rb.video_lane.lock().segments.iter().any(|s| s.spilled) {
                spilled_observed = true;
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(spilled_observed);

        let (v_raw, a_raw, _) = rb.clone_raw_ranges_o1(Some(0));
        assert!(!v_raw.is_empty());
        assert!(!a_raw.is_empty());
        assert!(v_raw.iter().all(|(_, _, p)| !p.data.is_empty()));
        assert!(rb.audio_items.try_lock().is_some());
    }

    #[test]
    fn test_snapshot_range_pin_survives_eviction_and_releases() {
        let rb = RingBuffer::new(Duration::from_secs(5), 256);
        rb.set_active_context(CaptureContext::Game);
        for seg in 0..8u64 {
            let base = 1_000 + seg * 1_000;
            rb.push_video(base, make_video(base, true, 4096));
            rb.push_video(base + 500, make_video(base + 500, false, 4096));
            rb.push_audio(base, make_audio(base, 64));
        }

        let snap = rb.snapshot_range(2_300, 4_500);
        assert!(!snap.is_empty());
        assert_eq!(snap.first_video_pts_ms(), Some(2_000));
        assert!(rb.total_pin_refcount() >= 3);

        for seg in 8..30u64 {
            let base = 1_000 + seg * 1_000;
            rb.push_video(base, make_video(base, true, 4096));
            rb.push_video(base + 500, make_video(base + 500, false, 4096));
            rb.push_audio(base, make_audio(base, 64));
        }

        let mut streamed_first: Option<u64> = None;
        let mut first_is_idr = false;
        let mut streamed_count = 0usize;
        snap.for_each_video_gop(|gop| {
            for pkt in gop {
                if streamed_first.is_none() {
                    streamed_first = Some(pkt.pts_ms);
                    first_is_idr = pkt.is_keyframe;
                }
                streamed_count += 1;
            }
            Ok(())
        })
        .unwrap();

        assert_eq!(streamed_first, Some(2_000));
        assert!(first_is_idr);
        assert!(streamed_count >= 6);

        drop(snap);
        assert_eq!(rb.total_pin_refcount(), 0);
        assert_eq!(rb.pinned_segment_count(), 0);
    }

    #[test]
    fn test_snapshot_range_idr_start_av_align_and_duration_bounds() {
        let rb = RingBuffer::new(Duration::from_secs(60), 2048);
        rb.set_active_context(CaptureContext::Game);
        let gop_ms = 1_000u64;
        for sec in 0..10u64 {
            let base = 10_000 + sec * gop_ms;
            for f in 0..30u64 {
                let ts = base + (f * gop_ms) / 30;
                rb.push_video(ts, make_video(ts, f == 0, 1024));
            }
            for a in 0..46u64 {
                let ats = base + (a * 1024 * 1000) / 48_000;
                rb.push_audio(ats, make_audio(ats, 64));
            }
        }

        let req_start = 12_400u64;
        let req_end = 17_400u64;
        let req_dur = req_end - req_start;
        let snap = rb.snapshot_range(req_start, req_end);
        let v_first = snap.first_video_pts_ms().unwrap();
        let v_last = snap.last_video_pts_ms().unwrap();
        assert_eq!(v_first, 12_000);
        let actual_dur = v_last.saturating_sub(v_first);
        assert!(actual_dur >= req_dur);
        assert!(actual_dur <= req_dur + gop_ms + 34);
        let a_first = snap.audio_packets().first().unwrap().pts_ms;
        assert!(a_first.abs_diff(v_first) <= 22);
        drop(snap);
        assert_eq!(rb.total_pin_refcount(), 0);
    }

    #[test]
    fn test_watermark_wait_and_video_thread_o1_50_consecutive_saves() {
        let rb = RingBuffer::new(Duration::from_secs(60), 4096);
        let frame_budget_ms = 16u64;
        let mut ts_ms = 1_000u64;
        let mut max_request_us = 0u128;
        let mut max_frame_gap_ms = 0u64;
        let mut prev_ts = ts_ms;

        for save_idx in 0..50u64 {
            let req_t0 = std::time::Instant::now();
            super::super::worker::request_save_watermark_o1(ts_ms + frame_budget_ms);
            let req_us = req_t0.elapsed().as_micros();
            if req_us > max_request_us {
                max_request_us = req_us;
            }
            let _ = save_idx;
            ts_ms += frame_budget_ms;
            let gap = ts_ms.saturating_sub(prev_ts);
            if gap > max_frame_gap_ms {
                max_frame_gap_ms = gap;
            }
            prev_ts = ts_ms;
            rb.push_video(ts_ms, make_video(ts_ms, ts_ms % 960 == 0, 512));
            assert!(rb.wait_for_video_pts(ts_ms, Duration::from_millis(50)));
        }

        assert!(max_request_us <= 100);
        assert!(max_frame_gap_ms <= frame_budget_ms);
    }

    #[test]
    fn test_low_ram_budget_clamps_max_clip_duration() {
        let low_ram_budget = 20 * 1024 * 1024;
        let (clamped_ms, was_clamped) = validate_and_clamp_retention_ms(
            10_000,
            60_000,
            RETENTION_SAFETY_MARGIN_MS,
            20_000_000,
            low_ram_budget,
        );
        assert!(was_clamped);
        assert!(clamped_ms < 60_000);
        assert!(clamped_ms >= 5_000);

        let ample_budget = 256 * 1024 * 1024;
        let (unchanged_ms, not_clamped) = validate_and_clamp_retention_ms(
            10_000,
            30_000,
            RETENTION_SAFETY_MARGIN_MS,
            10_000_000,
            ample_budget,
        );
        assert!(!not_clamped);
        assert_eq!(unchanged_ms, 30_000);
    }

    #[test]
    fn test_single_segment_pin_prevents_slot_eviction() {
        let ring = RingBuffer::new(Duration::from_secs(10), 64);
        ring.max_video_bytes.store(2048, Ordering::Release);
        ring.push_video(1_000, make_video(1_000, true, 512));
        ring.push_video(1_033, make_video(1_033, false, 512));

        let snap = ring.snapshot_range(1_000, 2_000);
        assert_eq!(snap.pinned_gop_count(), 1);
        assert_eq!(ring.pinned_segment_count(), 1);

        for i in 2..12u64 {
            ring.push_video(1_000 + i * 33, make_video(1_000 + i * 33, false, 512));
        }

        let mut first_pts = None;
        snap.for_each_video_gop(|pkts| {
            first_pts = pkts.first().map(|p| p.pts_ms);
            Ok(())
        })
        .unwrap();
        assert_eq!(first_pts, Some(1_000));
        drop(snap);
        assert_eq!(ring.pinned_segment_count(), 0);
    }

    #[test]
    fn test_game_only_snapshot_never_leaks_desktop_or_social_frames() {
        let rb = RingBuffer::new(Duration::from_secs(60), 256);
        rb.set_active_context(CaptureContext::Desktop);
        rb.push_video(1_000, make_video(1_000, true, 512));
        rb.push_video(1_033, make_video(1_033, false, 512));
        rb.set_active_context(CaptureContext::Social);
        rb.push_video(2_000, make_video(2_000, true, 512));
        rb.set_active_context(CaptureContext::Media);
        rb.push_video(3_000, make_video(3_000, true, 512));
        rb.push_audio(1_000, make_audio(1_000, 64));

        let (v_win, a_win) = rb.snapshot_window(1_000, 3_500, true);
        assert!(v_win.is_empty());
        assert!(a_win.is_empty());

        let snap = rb.snapshot_range_for_context(1_000, 3_500, Some(CaptureContext::Game));
        assert!(snap.is_empty());

        rb.set_active_context(CaptureContext::Game);
        rb.push_video(4_000, make_video(4_000, true, 512));
        rb.push_video(4_033, make_video(4_033, false, 512));
        rb.set_active_context(CaptureContext::Desktop);
        rb.push_video(4_066, make_video(4_066, false, 512));

        let snap_mixed = rb.snapshot_range_for_context(1_000, 5_000, Some(CaptureContext::Game));
        assert_eq!(snap_mixed.pinned_gop_count(), 1);
        assert_eq!(snap_mixed.first_video_pts_ms(), Some(4_000));
        let mut pts_out = Vec::new();
        snap_mixed
            .for_each_video_gop(|pkts| {
                pts_out.extend(pkts.iter().map(|p| p.pts_ms));
                Ok(())
            })
            .unwrap();
        assert_eq!(pts_out, vec![4_000, 4_033]);
    }

    #[test]
    fn test_snapshot_stops_on_context_or_codec_change_and_clear_keeps_pinned() {
        let rb = RingBuffer::new(Duration::from_secs(60), 256);
        let c1 = super::super::encoder::CodecContextInfo {
            width: 1920,
            height: 1080,
            fps: 60,
            sps: vec![0x67, 0x64],
            pps: vec![0x68, 0xEE],
        };
        let c2 = super::super::encoder::CodecContextInfo {
            width: 1280,
            height: 720,
            fps: 60,
            sps: vec![0x67, 0x42],
            pps: vec![0x68, 0xCE],
        };
        rb.set_active_context(CaptureContext::Game);
        rb.push_video_with_codec(1_000, make_video(1_000, true, 512), Some(c1.clone()));
        rb.set_active_context(CaptureContext::Desktop);
        rb.push_video_with_codec(2_000, make_video(2_000, true, 512), Some(c1.clone()));
        rb.set_active_context(CaptureContext::Game);
        rb.push_video_with_codec(3_000, make_video(3_000, true, 512), Some(c1.clone()));
        rb.push_video_with_codec(4_000, make_video(4_000, true, 512), Some(c2));

        let snap_contiguous = rb.snapshot_range_for_context(1_000, 3_500, Some(CaptureContext::Game));
        assert_eq!(snap_contiguous.pinned_gop_count(), 1);
        assert_eq!(snap_contiguous.first_video_pts_ms(), Some(1_000));
        assert_eq!(snap_contiguous.codec_info(), Some(&c1));

        let snap_codec_split = rb.snapshot_range_for_context(3_000, 4_500, Some(CaptureContext::Game));
        assert_eq!(snap_codec_split.pinned_gop_count(), 1);
        assert_eq!(snap_codec_split.first_video_pts_ms(), Some(3_000));

        rb.clear();
        assert_eq!(rb.pinned_segment_count(), 2);
        drop(snap_contiguous);
        drop(snap_codec_split);
        rb.clear();
        assert_eq!(rb.pinned_segment_count(), 0);
    }

    fn make_tagged_video(
        ts_ms: u64,
        keyframe: bool,
        tag: u8,
        payload_len: usize,
    ) -> Arc<CompressedPacket> {
        let pts = (ts_ms as i64) * 90;
        Arc::new(CompressedPacket {
            kind: PacketKind::Video,
            pts_ms: ts_ms,
            pts,
            dts: pts - 90,
            duration: 1500,
            is_keyframe: keyframe,
            data: Bytes::from(vec![tag; payload_len]),
            stems: None,
        })
    }

    #[test]
    fn test_spill_file_circular_wrap_preserves_live_extents() {
        let mut sp = SpillFile::open_with_cap(1024).unwrap();
        let g0 = vec![(100, Bytes::from(vec![0x11u8; 300]))];
        let g1 = vec![(200, Bytes::from(vec![0x22u8; 400]))];
        let g2 = vec![(300, Bytes::from(vec![0x33u8; 250]))];
        let g3 = vec![(400, Bytes::from(vec![0x44u8; 250]))];
        let g_big = vec![(500, Bytes::from(vec![0x55u8; 600]))];

        let l0 = sp.append_gop(&g0, &[]).unwrap();
        assert_eq!(l0[0].1, (0, 300));
        let l1 = sp.append_gop(&g1, &[(0, 300)]).unwrap();
        assert_eq!(l1[0].1, (300, 400));

        let l2 = sp.append_gop(&g2, &[(0, 300), (300, 700)]).unwrap();
        assert_eq!(l2[0].1, (700, 250));

        let l3 = sp.append_gop(&g3, &[(300, 700), (700, 950)]).unwrap();
        assert_eq!(l3[0].1, (0, 250));

        assert!(sp.append_gop(&g_big, &[(0, 250), (300, 700), (700, 950)]).is_none());

        let mut buf = vec![0u8; 400];
        sp.file.seek(SeekFrom::Start(300)).unwrap();
        sp.file.read_exact(&mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0x22));

        let mut buf3 = vec![0u8; 250];
        sp.file.seek(SeekFrom::Start(0)).unwrap();
        sp.file.read_exact(&mut buf3).unwrap();
        assert!(buf3.iter().all(|&b| b == 0x44));
    }

    #[test]
    fn test_spill_ring_wraps_without_overwriting_pinned_gops() {
        let mut rb = RingBuffer::new(Duration::from_secs(10), 256);
        rb.resident_budget_bytes = 2048;
        rb.spill_cap_bytes = 8192;
        rb.max_video_bytes.store(64 * 1024, Ordering::Release);
        rb.set_active_context(CaptureContext::Game);

        for i in 0..5u64 {
            let ts = 1_000 + i * 1_000;
            rb.push_video(ts, make_tagged_video(ts, true, (0x10 + i) as u8, 2048));
        }

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut pinned_snap = None;
        while std::time::Instant::now() < deadline {
            let ready = {
                let lane = rb.video_lane.lock();
                lane.segments.iter().any(|s| s.start_ms == 2_000 && s.spilled)
            };
            if ready {
                pinned_snap = Some(rb.snapshot_range(2_000, 2_500));
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let snap = pinned_snap.expect("segment at 2000ms must spill");

        for i in 5..14u64 {
            let ts = 1_000 + i * 1_000;
            rb.push_video(ts, make_tagged_video(ts, true, (0x10 + i) as u8, 2048));
            thread::sleep(Duration::from_millis(10));
        }

        let mut read_bytes = Vec::new();
        snap.for_each_video_gop(|pkts| {
            for p in pkts {
                read_bytes.extend_from_slice(&p.data);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(read_bytes.len(), 2048);
        assert!(read_bytes.iter().all(|&b| b == 0x11));

        drop(snap);
        let deadline2 = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline2 {
            let any_pending = rb.video_lane.lock().segments.iter().any(|s| s.spill_pending);
            if !any_pending {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!rb.video_lane.lock().segments.iter().any(|s| s.spill_pending));
    }

    #[test]
    fn test_spill_gen_mismatch_clears_pending_and_rejects_delayed_write_after_reset() {
        let mut rb = RingBuffer::new(Duration::from_secs(60), 256);
        rb.resident_budget_bytes = 1024;
        rb.spill_cap_bytes = 16384;
        rb.set_active_context(CaptureContext::Game);

        rb.push_video(1_000, make_tagged_video(1_000, true, 0x7A, 2048));
        rb.push_video(2_000, make_tagged_video(2_000, true, 0x7B, 2048));
        rb.push_video(3_000, make_tagged_video(3_000, true, 0x7C, 2048));

        let snap = rb.snapshot_range(1_000, 1_500);
        let seg_id = {
            let mut lane = rb.video_lane.lock();
            let seg = lane.segments.front_mut().unwrap();
            seg.spill_pending = true;
            seg.spilled = false;
            seg.id
        };
        let old_gen = rb.spill_gen.load(Ordering::Acquire);
        let old_epoch = rb.spill_epoch.load(Ordering::Acquire);

        rb.clear();
        assert_eq!(rb.pinned_segment_count(), 1);
        assert_ne!(rb.spill_gen.load(Ordering::Acquire), old_gen);

        let tx = rb.ensure_spill_worker().unwrap();
        tx.try_send(SpillCommand::Write {
            generation: old_gen,
            epoch: old_epoch,
            segs: vec![(seg_id, vec![(1_000, Bytes::from(vec![0x7Au8; 2048]))])],
        })
        .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            let pending = rb.video_lane.lock().segments[0].spill_pending;
            if !pending {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        {
            let lane = rb.video_lane.lock();
            assert!(!lane.segments[0].spill_pending);
            assert!(!lane.segments[0].spilled);
        }

        drop(snap);
        rb.clear();
        let new_epoch = rb.spill_epoch.load(Ordering::Acquire);
        assert!(new_epoch > old_epoch);

        tx.try_send(SpillCommand::Write {
            generation: old_gen,
            epoch: old_epoch,
            segs: vec![(999_999, vec![(1_000, Bytes::from(vec![0x99u8; 2048]))])],
        })
        .unwrap();
        rb.push_video(4_000, make_tagged_video(4_000, true, 0x7D, 2048));
        thread::sleep(Duration::from_millis(50));

        let spill_path_opt = rb.video_lane.lock().spill_path.clone();
        if let Some(ref p) = spill_path_opt {
            let meta_len = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            assert_eq!(meta_len, 0);
        }
    }

    #[test]
    fn test_retention_budget_clamps_snapshot_range_away_from_evicted_gops() {
        let rb = RingBuffer::new(Duration::from_secs(120), 256);
        let bps = 200_000_000u64;
        rb.set_limits_for_bitrate(Duration::from_secs(120), bps, 128, 1);
        rb.max_video_bytes.store(64 * 1024, Ordering::Release);
        let (clip_ms, clamped) =
            rb.validate_retention_for_budget(10_000, 120_000, bps, spill_budget_bytes());
        assert!(clamped);
        let eff_ms = rb.apply_retention_budget(clip_ms, clamped, bps, spill_budget_bytes());
        assert!(eff_ms < 120_000);
        assert_eq!(rb.effective_retention_ms(), eff_ms);

        rb.set_active_context(CaptureContext::Game);
        for i in 0..20u64 {
            let ts = 1_000 + i * 1_000;
            rb.push_video(ts, make_video(ts, true, 8 * 1024));
        }

        let oldest = rb.video_lane.lock().segments.front().unwrap().start_ms;
        assert!(oldest > 1_000);

        let snap_evicted = rb.snapshot_range(1_000, oldest - 500);
        assert!(snap_evicted.is_empty());

        let snap_full = rb.snapshot_range(1_000, 20_000);
        assert!(!snap_full.is_empty());
        let first = snap_full.first_video_pts_ms().unwrap();
        assert!(first >= oldest);
        assert!(snap_full.requested_start_pts_ms() >= oldest);
    }
}