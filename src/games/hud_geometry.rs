use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use crate::games::definitions::*;

pub const DESIGN_ASPECT: f32 = 16.0 / 9.0;
pub const MIN_ROI_SIZE: u32 = 8;

static HUD_GEOMETRY_ENABLED: AtomicBool = AtomicBool::new(true);
static ENV_HUD_GEOMETRY_DISABLED: OnceLock<bool> = OnceLock::new();

pub fn set_hud_geometry_resolver_enabled(enabled: bool) {
    HUD_GEOMETRY_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn is_hud_geometry_resolver_enabled() -> bool {
    let env_disabled = *ENV_HUD_GEOMETRY_DISABLED.get_or_init(|| {
        std::env::var("CLOTCH_DISABLE_HUD_GEOMETRY")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
            .unwrap_or(false)
    });
    !env_disabled && HUD_GEOMETRY_ENABLED.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FrameSize {
    pub width: u32,
    pub height: u32,
}

impl FrameSize {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl PixelRect {
    pub fn center_x(self) -> f32 {
        self.x as f32 + (self.width as f32) * 0.5
    }

    pub fn center_y(self) -> f32 {
        self.y as f32 + (self.height as f32) * 0.5
    }

    pub const fn right(self) -> u32 {
        self.x + self.width
    }

    pub const fn bottom(self) -> u32 {
        self.y + self.height
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum HudAnchor {
    TopLeft = 0,
    TopCenter = 1,
    TopRight = 2,
    CenterLeft = 3,
    Center = 4,
    CenterRight = 5,
    BottomLeft = 6,
    BottomCenter = 7,
    BottomRight = 8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum HudScaleMode {
    SafeArea16x9Centered = 0,
    StretchToFrame = 1,
    Letterboxed = 2,
    PillarBoxed = 3,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoiProfile {
    pub anchor: HudAnchor,
    pub offset_x_h: f32,
    pub offset_y_h: f32,
    pub width_h: f32,
    pub height_h: f32,
    pub scale_mode: HudScaleMode,
}

impl RoiProfile {
    pub const fn new(
        anchor: HudAnchor,
        offset_x_h: f32,
        offset_y_h: f32,
        width_h: f32,
        height_h: f32,
        scale_mode: HudScaleMode,
    ) -> Self {
        Self {
            anchor,
            offset_x_h,
            offset_y_h,
            width_h,
            height_h,
            scale_mode,
        }
    }

    pub fn from_normalized_16x9(
        norm_cx: f32,
        norm_cy: f32,
        side_at_1080: f32,
        scale_mode: HudScaleMode,
    ) -> Self {
        let side_h = side_at_1080 / 1080.0;
        Self {
            anchor: HudAnchor::TopCenter,
            offset_x_h: (norm_cx - 0.5) * DESIGN_ASPECT,
            offset_y_h: norm_cy,
            width_h: side_h,
            height_h: side_h,
            scale_mode,
        }
    }
}

pub trait HudProfileSource {
    fn primary_roi_profile(&self) -> RoiProfile;

    fn control_roi_profile(&self) -> Option<RoiProfile> {
        None
    }

    fn objective_roi_profile(&self) -> Option<RoiProfile> {
        None
    }
}

impl HudProfileSource for HudGameProfile {
    fn primary_roi_profile(&self) -> RoiProfile {
        let (cx, cy) = match self {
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
        RoiProfile::from_normalized_16x9(cx, cy, 36.0, HudScaleMode::SafeArea16x9Centered)
    }

    fn control_roi_profile(&self) -> Option<RoiProfile> {
        let p = self.primary_roi_profile();
        Some(RoiProfile::from_normalized_16x9(
            0.35,
            p.offset_y_h,
            36.0,
            p.scale_mode,
        ))
    }

    fn objective_roi_profile(&self) -> Option<RoiProfile> {
        match self {
            HudGameProfile::Battlefield
            | HudGameProfile::CallOfDuty
            | HudGameProfile::ArcRaiders
            | HudGameProfile::Overwatch2
            | HudGameProfile::TheFinals => Some(RoiProfile::from_normalized_16x9(
                0.50,
                0.175,
                36.0,
                HudScaleMode::SafeArea16x9Centered,
            )),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EffectiveHudRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

pub fn compute_effective_hud_rect(frame: FrameSize, mode: HudScaleMode) -> EffectiveHudRect {
    let wf = frame.width as f32;
    let hf = frame.height as f32;
    if wf <= 0.0 || hf <= 0.0 {
        return EffectiveHudRect {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        };
    }
    let cur_aspect = wf / hf;
    match mode {
        HudScaleMode::StretchToFrame => EffectiveHudRect {
            x: 0.0,
            y: 0.0,
            width: wf,
            height: hf,
        },
        HudScaleMode::SafeArea16x9Centered => {
            if cur_aspect > DESIGN_ASPECT {
                let hud_w = hf * DESIGN_ASPECT;
                EffectiveHudRect {
                    x: (wf - hud_w) * 0.5,
                    y: 0.0,
                    width: hud_w,
                    height: hf,
                }
            } else if cur_aspect < DESIGN_ASPECT {
                let hud_h = wf / DESIGN_ASPECT;
                EffectiveHudRect {
                    x: 0.0,
                    y: (hf - hud_h) * 0.5,
                    width: wf,
                    height: hud_h,
                }
            } else {
                EffectiveHudRect {
                    x: 0.0,
                    y: 0.0,
                    width: wf,
                    height: hf,
                }
            }
        }
        HudScaleMode::Letterboxed => {
            if cur_aspect < DESIGN_ASPECT {
                let hud_h = wf / DESIGN_ASPECT;
                EffectiveHudRect {
                    x: 0.0,
                    y: (hf - hud_h) * 0.5,
                    width: wf,
                    height: hud_h,
                }
            } else {
                EffectiveHudRect {
                    x: 0.0,
                    y: 0.0,
                    width: wf,
                    height: hf,
                }
            }
        }
        HudScaleMode::PillarBoxed => {
            if cur_aspect > DESIGN_ASPECT {
                let hud_w = hf * DESIGN_ASPECT;
                EffectiveHudRect {
                    x: (wf - hud_w) * 0.5,
                    y: 0.0,
                    width: hud_w,
                    height: hf,
                }
            } else {
                EffectiveHudRect {
                    x: 0.0,
                    y: 0.0,
                    width: wf,
                    height: hf,
                }
            }
        }
    }
}

fn anchor_origin(hud: EffectiveHudRect, anchor: HudAnchor) -> (f32, f32) {
    let ax = match anchor {
        HudAnchor::TopLeft | HudAnchor::CenterLeft | HudAnchor::BottomLeft => hud.x,
        HudAnchor::TopCenter | HudAnchor::Center | HudAnchor::BottomCenter => {
            hud.x + hud.width * 0.5
        }
        HudAnchor::TopRight | HudAnchor::CenterRight | HudAnchor::BottomRight => hud.x + hud.width,
    };
    let ay = match anchor {
        HudAnchor::TopLeft | HudAnchor::TopCenter | HudAnchor::TopRight => hud.y,
        HudAnchor::CenterLeft | HudAnchor::Center | HudAnchor::CenterRight => {
            hud.y + hud.height * 0.5
        }
        HudAnchor::BottomLeft | HudAnchor::BottomCenter | HudAnchor::BottomRight => {
            hud.y + hud.height
        }
    };
    (ax, ay)
}

fn round_to_even_u32(val: f32) -> u32 {
    if !val.is_finite() || val <= 0.0 {
        return 0;
    }
    let half = (val * 0.5).round();
    if half <= 0.0 {
        0
    } else if half >= (u32::MAX / 2) as f32 {
        u32::MAX & !1
    } else {
        (half as u32) * 2
    }
}

pub fn resolve_roi(
    profile: &RoiProfile,
    frame: FrameSize,
    mode: HudScaleMode,
    user_scale: f32,
) -> Option<PixelRect> {
    if frame.width < MIN_ROI_SIZE || frame.height < MIN_ROI_SIZE {
        return None;
    }
    if !user_scale.is_finite()
        || user_scale <= 0.0
        || !profile.offset_x_h.is_finite()
        || !profile.offset_y_h.is_finite()
        || !profile.width_h.is_finite()
        || !profile.height_h.is_finite()
        || profile.width_h <= 0.0
        || profile.height_h <= 0.0
    {
        return None;
    }

    let max_w = frame.width & !1;
    let max_h = frame.height & !1;
    if max_w < MIN_ROI_SIZE || max_h < MIN_ROI_SIZE {
        return None;
    }

    let hud = compute_effective_hud_rect(frame, mode);
    if hud.width <= 0.0 || hud.height <= 0.0 {
        return None;
    }

    let unit_x = hud.width / DESIGN_ASPECT;
    let unit_y = hud.height;
    let (ax, ay) = anchor_origin(hud, profile.anchor);

    let cx = ax + profile.offset_x_h * unit_x * user_scale;
    let cy = ay + profile.offset_y_h * unit_y * user_scale;
    let rw = profile.width_h * unit_x * user_scale;
    let rh = profile.height_h * unit_y * user_scale;

    if !cx.is_finite() || !cy.is_finite() || !rw.is_finite() || !rh.is_finite() {
        return None;
    }

    let left = cx - rw * 0.5;
    let top = cy - rh * 0.5;
    let right = cx + rw * 0.5;
    let bottom = cy + rh * 0.5;

    let max_wf = max_w as f32;
    let max_hf = max_h as f32;

    if right <= 0.0 || bottom <= 0.0 || left >= max_wf || top >= max_hf {
        return None;
    }

    let cl = left.clamp(0.0, max_wf);
    let ct = top.clamp(0.0, max_hf);
    let cr = right.clamp(0.0, max_wf);
    let cb = bottom.clamp(0.0, max_hf);

    let clamped_w = cr - cl;
    let clamped_h = cb - ct;
    if clamped_w < 1.0 || clamped_h < 1.0 {
        return None;
    }

    let w = round_to_even_u32(clamped_w.max(MIN_ROI_SIZE as f32)).clamp(MIN_ROI_SIZE, max_w);
    let h = round_to_even_u32(clamped_h.max(MIN_ROI_SIZE as f32)).clamp(MIN_ROI_SIZE, max_h);

    let max_x = max_w - w;
    let max_y = max_h - h;

    let ideal_x = ((cl + cr) * 0.5 - (w as f32) * 0.5).clamp(0.0, max_x as f32);
    let ideal_y = ((ct + cb) * 0.5 - (h as f32) * 0.5).clamp(0.0, max_y as f32);

    let x = round_to_even_u32(ideal_x).min(max_x);
    let y = round_to_even_u32(ideal_y).min(max_y);

    Some(PixelRect {
        x,
        y,
        width: w,
        height: h,
    })
}

pub fn resolve_primary_roi<S: HudProfileSource>(
    source: &S,
    frame: FrameSize,
    user_scale: f32,
) -> Option<PixelRect> {
    let profile = source.primary_roi_profile();
    resolve_roi(&profile, frame, profile.scale_mode, user_scale)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MemoKey {
    anchor: u8,
    offset_x_bits: u32,
    offset_y_bits: u32,
    width_bits: u32,
    height_bits: u32,
    frame_w: u32,
    frame_h: u32,
    mode: u8,
    user_scale_bits: u32,
}

impl MemoKey {
    fn from_args(
        profile: &RoiProfile,
        frame: FrameSize,
        mode: HudScaleMode,
        user_scale: f32,
    ) -> Self {
        Self {
            anchor: profile.anchor as u8,
            offset_x_bits: profile.offset_x_h.to_bits(),
            offset_y_bits: profile.offset_y_h.to_bits(),
            width_bits: profile.width_h.to_bits(),
            height_bits: profile.height_h.to_bits(),
            frame_w: frame.width,
            frame_h: frame.height,
            mode: mode as u8,
            user_scale_bits: user_scale.to_bits(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct MemoSlot {
    occupied: bool,
    key: MemoKey,
    value: Option<PixelRect>,
}

const MEMO_CAPACITY: usize = 16;

#[derive(Clone, Copy, Debug)]
pub struct RoiMemoizer {
    slots: [MemoSlot; MEMO_CAPACITY],
    next_evict: usize,
    recompute_count: u64,
}

impl Default for RoiMemoizer {
    fn default() -> Self {
        Self::new()
    }
}

impl RoiMemoizer {
    pub const fn new() -> Self {
        let empty = MemoSlot {
            occupied: false,
            key: MemoKey {
                anchor: 0,
                offset_x_bits: 0,
                offset_y_bits: 0,
                width_bits: 0,
                height_bits: 0,
                frame_w: 0,
                frame_h: 0,
                mode: 0,
                user_scale_bits: 0,
            },
            value: None,
        };
        Self {
            slots: [empty; MEMO_CAPACITY],
            next_evict: 0,
            recompute_count: 0,
        }
    }

    pub fn resolve(
        &mut self,
        profile: &RoiProfile,
        frame: FrameSize,
        mode: HudScaleMode,
        user_scale: f32,
    ) -> Option<PixelRect> {
        let key = MemoKey::from_args(profile, frame, mode, user_scale);
        for slot in &self.slots {
            if slot.occupied && slot.key == key {
                return slot.value;
            }
        }
        let value = resolve_roi(profile, frame, mode, user_scale);
        self.recompute_count = self.recompute_count.saturating_add(1);
        let idx = self.next_evict % MEMO_CAPACITY;
        self.slots[idx] = MemoSlot {
            occupied: true,
            key,
            value,
        };
        self.next_evict = (idx + 1) % MEMO_CAPACITY;
        value
    }

    pub fn recompute_count(&self) -> u64 {
        self.recompute_count
    }

    pub fn clear(&mut self) {
        for slot in &mut self.slots {
            slot.occupied = false;
        }
        self.next_evict = 0;
    }
}

thread_local! {
    static THREAD_LOCAL_MEMOIZER: Cell<RoiMemoizer> = const { Cell::new(RoiMemoizer::new()) };
}

pub fn resolve_roi_cached(
    profile: &RoiProfile,
    frame: FrameSize,
    mode: HudScaleMode,
    user_scale: f32,
) -> Option<PixelRect> {
    THREAD_LOCAL_MEMOIZER.with(|cell| {
        let mut memo = cell.get();
        let rect = memo.resolve(profile, frame, mode, user_scale);
        cell.set(memo);
        rect
    })
}

const HEALTH_WINDOW_LEN: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoiHealthStatus {
    pub roi_suspect: bool,
    pub variance: f32,
    pub flat_duration_ms: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct RoiHealth {
    samples: [f32; HEALTH_WINDOW_LEN],
    count: usize,
    cursor: usize,
    flat_threshold_ms: u64,
    min_variance: f32,
    flat_since_ms: Option<u64>,
}

impl RoiHealth {
    pub const fn new(flat_threshold_ms: u64, min_variance: f32) -> Self {
        Self {
            samples: [0.0; HEALTH_WINDOW_LEN],
            count: 0,
            cursor: 0,
            flat_threshold_ms,
            min_variance,
            flat_since_ms: None,
        }
    }

    pub fn reset(&mut self) {
        self.count = 0;
        self.cursor = 0;
        self.flat_since_ms = None;
    }

    pub fn observe(
        &mut self,
        sample_luma: f32,
        now_ms: u64,
        match_active: bool,
    ) -> RoiHealthStatus {
        if !match_active {
            self.flat_since_ms = None;
            return RoiHealthStatus {
                roi_suspect: false,
                variance: 0.0,
                flat_duration_ms: 0,
            };
        }

        let clean = if sample_luma.is_finite() {
            sample_luma
        } else {
            0.0
        };
        self.samples[self.cursor] = clean;
        self.cursor = (self.cursor + 1) % HEALTH_WINDOW_LEN;
        if self.count < HEALTH_WINDOW_LEN {
            self.count += 1;
        }

        if self.count < 2 {
            return RoiHealthStatus {
                roi_suspect: false,
                variance: 0.0,
                flat_duration_ms: 0,
            };
        }

        let mut sum = 0.0f64;
        for &s in &self.samples[..self.count] {
            sum += s as f64;
        }
        let mean = sum / (self.count as f64);
        let mut sq_sum = 0.0f64;
        for &s in &self.samples[..self.count] {
            let d = (s as f64) - mean;
            sq_sum += d * d;
        }
        let variance = (sq_sum / (self.count as f64)) as f32;

        if variance < self.min_variance {
            if self.flat_since_ms.is_none() {
                self.flat_since_ms = Some(now_ms);
            }
        } else {
            self.flat_since_ms = None;
        }

        let flat_duration_ms = self
            .flat_since_ms
            .map_or(0, |start| now_ms.saturating_sub(start));
        let roi_suspect = flat_duration_ms > self.flat_threshold_ms;

        RoiHealthStatus {
            roi_suspect,
            variance,
            flat_duration_ms,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HudProfileConfidence {
    Verified,
    Unverified,
}

#[cfg(debug_assertions)]
static ROI_BOUNDS_WARNED: AtomicBool = AtomicBool::new(false);

pub fn resolve_roi_in_dest(
    profile: &RoiProfile,
    frame: FrameSize,
    dest_rect: PixelRect,
) -> Option<PixelRect> {
    if dest_rect.width < MIN_ROI_SIZE
        || dest_rect.height < MIN_ROI_SIZE
        || frame.width < MIN_ROI_SIZE
        || frame.height < MIN_ROI_SIZE
    {
        return None;
    }
    let local_frame = FrameSize::new(dest_rect.width, dest_rect.height);
    let local_rect = resolve_roi(profile, local_frame, profile.scale_mode, 1.0)?;
    let abs_x = dest_rect.x.saturating_add(local_rect.x);
    let abs_y = dest_rect.y.saturating_add(local_rect.y);
    let clamped_w = local_rect.width.min(frame.width.saturating_sub(abs_x));
    let clamped_h = local_rect.height.min(frame.height.saturating_sub(abs_y));
    if clamped_w < MIN_ROI_SIZE || clamped_h < MIN_ROI_SIZE {
        #[cfg(debug_assertions)]
        if !ROI_BOUNDS_WARNED.swap(true, Ordering::AcqRel) {
            crate::recorder::diag::log_line(
                "HUD_ROI_WARN",
                &format!(
                    "degenerate ROI frame={}x{} dest={}x{}",
                    frame.width, frame.height, dest_rect.width, dest_rect.height
                ),
            );
        }
        return None;
    }
    Some(PixelRect {
        x: abs_x,
        y: abs_y,
        width: clamped_w,
        height: clamped_h,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_valid_even_in_bounds(rect: PixelRect, frame: FrameSize) {
        assert_eq!(rect.x % 2, 0, "x not even: {rect:?}");
        assert_eq!(rect.y % 2, 0, "y not even: {rect:?}");
        assert_eq!(rect.width % 2, 0, "width not even: {rect:?}");
        assert_eq!(rect.height % 2, 0, "height not even: {rect:?}");
        assert!(rect.width >= MIN_ROI_SIZE, "width < 8: {rect:?}");
        assert!(rect.height >= MIN_ROI_SIZE, "height < 8: {rect:?}");
        assert!(rect.right() <= frame.width, "right exceeds frame: {rect:?} vs {frame:?}");
        assert!(rect.bottom() <= frame.height, "bottom exceeds frame: {rect:?} vs {frame:?}");
    }

    #[test]
    fn test_table_driven_resolutions_and_golden_anchors() {
        let valorant_banner =
            RoiProfile::from_normalized_16x9(0.50, 0.812, 36.0, HudScaleMode::SafeArea16x9Centered);
        let top_left_hud = RoiProfile::new(
            HudAnchor::TopLeft,
            0.10,
            0.10,
            36.0 / 1080.0,
            36.0 / 1080.0,
            HudScaleMode::SafeArea16x9Centered,
        );

        struct Case {
            name: &'static str,
            frame: FrameSize,
            mode: HudScaleMode,
            profile: RoiProfile,
            golden_cx: f32,
            golden_cy: f32,
        }

        let cases = [
            Case {
                name: "1920x1080_valorant_center",
                frame: FrameSize::new(1920, 1080),
                mode: HudScaleMode::SafeArea16x9Centered,
                profile: valorant_banner,
                golden_cx: 960.0,
                golden_cy: 876.96,
            },
            Case {
                name: "2560x1440_valorant_center",
                frame: FrameSize::new(2560, 1440),
                mode: HudScaleMode::SafeArea16x9Centered,
                profile: valorant_banner,
                golden_cx: 1280.0,
                golden_cy: 1169.28,
            },
            Case {
                name: "3440x1440_21x9_safe_area_top_left",
                frame: FrameSize::new(3440, 1440),
                mode: HudScaleMode::SafeArea16x9Centered,
                profile: top_left_hud,
                golden_cx: 440.0 + 144.0,
                golden_cy: 144.0,
            },
            Case {
                name: "3440x1440_21x9_safe_area_center",
                frame: FrameSize::new(3440, 1440),
                mode: HudScaleMode::SafeArea16x9Centered,
                profile: valorant_banner,
                golden_cx: 1720.0,
                golden_cy: 1169.28,
            },
            Case {
                name: "3840x1080_32x9_safe_area_top_left",
                frame: FrameSize::new(3840, 1080),
                mode: HudScaleMode::SafeArea16x9Centered,
                profile: top_left_hud,
                golden_cx: 960.0 + 108.0,
                golden_cy: 108.0,
            },
            Case {
                name: "3840x1080_32x9_pillarboxed_center",
                frame: FrameSize::new(3840, 1080),
                mode: HudScaleMode::PillarBoxed,
                profile: valorant_banner,
                golden_cx: 1920.0,
                golden_cy: 876.96,
            },
            Case {
                name: "1280x1024_stretched_top_left",
                frame: FrameSize::new(1280, 1024),
                mode: HudScaleMode::StretchToFrame,
                profile: top_left_hud,
                golden_cx: 72.0,
                golden_cy: 102.4,
            },
            Case {
                name: "1440x1080_stretched_top_left",
                frame: FrameSize::new(1440, 1080),
                mode: HudScaleMode::StretchToFrame,
                profile: top_left_hud,
                golden_cx: 81.0,
                golden_cy: 108.0,
            },
            Case {
                name: "1440x1080_stretched_center",
                frame: FrameSize::new(1440, 1080),
                mode: HudScaleMode::StretchToFrame,
                profile: valorant_banner,
                golden_cx: 720.0,
                golden_cy: 876.96,
            },
            Case {
                name: "1024x768_letterboxed_center",
                frame: FrameSize::new(1024, 768),
                mode: HudScaleMode::Letterboxed,
                profile: valorant_banner,
                golden_cx: 512.0,
                golden_cy: 96.0 + 0.812 * 576.0,
            },
            Case {
                name: "1024x768_letterboxed_top_left",
                frame: FrameSize::new(1024, 768),
                mode: HudScaleMode::Letterboxed,
                profile: top_left_hud,
                golden_cx: 57.6,
                golden_cy: 96.0 + 57.6,
            },
        ];

        for c in cases {
            let rect = resolve_roi(&c.profile, c.frame, c.mode, 1.0)
                .unwrap_or_else(|| panic!("expected Some(rect) for {}", c.name));
            assert_valid_even_in_bounds(rect, c.frame);
            let dx = (rect.center_x() - c.golden_cx).abs();
            let dy = (rect.center_y() - c.golden_cy).abs();
            assert!(
                dx <= 1.0 && dy <= 1.0,
                "case {}: got center ({}, {}), golden ({}, {}), delta=({dx}, {dy})",
                c.name,
                rect.center_x(),
                rect.center_y(),
                c.golden_cx,
                c.golden_cy
            );
        }
    }

    #[test]
    fn test_degenerate_inputs_return_none() {
        let p = RoiProfile::from_normalized_16x9(0.5, 0.5, 36.0, HudScaleMode::SafeArea16x9Centered);
        assert!(resolve_roi(&p, FrameSize::new(6, 1080), p.scale_mode, 1.0).is_none());
        assert!(resolve_roi(&p, FrameSize::new(1920, 4), p.scale_mode, 1.0).is_none());
        assert!(resolve_roi(&p, FrameSize::new(1920, 1080), p.scale_mode, 0.0).is_none());
        assert!(resolve_roi(&p, FrameSize::new(1920, 1080), p.scale_mode, -1.0).is_none());
        assert!(resolve_roi(&p, FrameSize::new(1920, 1080), p.scale_mode, f32::NAN).is_none());
        assert!(resolve_roi(&p, FrameSize::new(1920, 1080), p.scale_mode, f32::INFINITY).is_none());

        let offscreen = RoiProfile::new(
            HudAnchor::TopLeft,
            -5.0,
            -5.0,
            0.05,
            0.05,
            HudScaleMode::SafeArea16x9Centered,
        );
        assert!(resolve_roi(&offscreen, FrameSize::new(1920, 1080), offscreen.scale_mode, 1.0).is_none());
    }

    #[test]
    fn test_hud_profile_source_trait_and_memoizer() {
        let mut memo = RoiMemoizer::new();
        let profile = HudGameProfile::Valorant.primary_roi_profile();
        let f1080 = FrameSize::new(1920, 1080);
        let f1440 = FrameSize::new(2560, 1440);

        let r1 = memo.resolve(&profile, f1080, profile.scale_mode, 1.0).unwrap();
        let r2 = memo.resolve(&profile, f1080, profile.scale_mode, 1.0).unwrap();
        assert_eq!(r1, r2);
        assert_eq!(memo.recompute_count(), 1);

        let r3 = memo.resolve(&profile, f1440, profile.scale_mode, 1.0).unwrap();
        assert_ne!(r1, r3);
        assert_eq!(memo.recompute_count(), 2);

        let r4 = memo.resolve(&profile, f1440, profile.scale_mode, 1.25).unwrap();
        assert_ne!(r3, r4);
        assert_eq!(memo.recompute_count(), 3);
    }

    #[test]
    fn test_roi_health_detects_flat_region_only_during_active_match() {
        let mut health = RoiHealth::new(10_000, 1.0);

        for i in 0..20u64 {
            let st = health.observe(120.0, i * 1_000, false);
            assert!(!st.roi_suspect);
        }

        let mut suspect_seen = false;
        for i in 0..15u64 {
            let st = health.observe(120.0, i * 1_000, true);
            if i <= 11 {
                assert!(!st.roi_suspect);
            } else if st.roi_suspect {
                suspect_seen = true;
            }
        }
        assert!(suspect_seen);

        let recovered = health.observe(210.0, 16_000, true);
        assert!(!recovered.roi_suspect);
        assert!(recovered.variance > 1.0);
    }

    #[test]
    fn test_property_random_sizes_64_to_8192_never_panic_and_stay_in_bounds() {
        let anchors = [
            HudAnchor::TopLeft,
            HudAnchor::TopCenter,
            HudAnchor::TopRight,
            HudAnchor::CenterLeft,
            HudAnchor::Center,
            HudAnchor::CenterRight,
            HudAnchor::BottomLeft,
            HudAnchor::BottomCenter,
            HudAnchor::BottomRight,
        ];
        let modes = [
            HudScaleMode::SafeArea16x9Centered,
            HudScaleMode::StretchToFrame,
            HudScaleMode::Letterboxed,
            HudScaleMode::PillarBoxed,
        ];

        let mut seed = 0xD1B5_4A32_D192_ED03u64;
        let mut next_u64 = || -> u64 {
            seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = seed;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        for _ in 0..10_000 {
            let w = 64 + (next_u64() % (8192 - 64 + 1)) as u32;
            let h = 64 + (next_u64() % (8192 - 64 + 1)) as u32;
            let anchor = anchors[(next_u64() as usize) % anchors.len()];
            let mode = modes[(next_u64() as usize) % modes.len()];
            let ox = ((next_u64() % 4000) as f32 / 1000.0) - 2.0;
            let oy = ((next_u64() % 4000) as f32 / 1000.0) - 2.0;
            let pw = ((next_u64() % 1000) as f32 / 1000.0) + 0.001;
            let ph = ((next_u64() % 1000) as f32 / 1000.0) + 0.001;
            let scale = ((next_u64() % 2500) as f32 / 1000.0) + 0.1;

            let profile = RoiProfile::new(anchor, ox, oy, pw, ph, mode);
            let frame = FrameSize::new(w, h);
            if let Some(rect) = resolve_roi(&profile, frame, mode, scale) {
                assert_valid_even_in_bounds(rect, frame);
            }
        }
    }

    #[test]
    fn test_resolve_roi_in_dest_multi_res_and_letterbox_offset() {
        let sizes = [
            FrameSize::new(1920, 1080),
            FrameSize::new(1280, 1024),
            FrameSize::new(1024, 768),
            FrameSize::new(2560, 1080),
            FrameSize::new(3440, 1440),
            FrameSize::new(1366, 768),
        ];
        let profile = HudGameProfile::Valorant.primary_roi_profile();
        for sz in sizes {
            let full_dest = PixelRect {
                x: 0,
                y: 0,
                width: sz.width,
                height: sz.height,
            };
            let roi = resolve_roi_in_dest(&profile, sz, full_dest).unwrap();
            assert!(roi.width >= MIN_ROI_SIZE && roi.height >= MIN_ROI_SIZE);
            assert!(roi.right() <= sz.width && roi.bottom() <= sz.height);
        }

        let canvas = FrameSize::new(1920, 1080);
        let pillarbox_dest = PixelRect {
            x: 285,
            y: 0,
            width: 1350,
            height: 1080,
        };
        let local = resolve_roi(&profile, FrameSize::new(1350, 1080), profile.scale_mode, 1.0).unwrap();
        let offset = resolve_roi_in_dest(&profile, canvas, pillarbox_dest).unwrap();
        assert_eq!(offset.x, pillarbox_dest.x + local.x);
        assert_eq!(offset.y, pillarbox_dest.y + local.y);
        assert_eq!(offset.width, local.width);
        assert_eq!(offset.height, local.height);
    }
}