pub type HudSampleHook = fn(&[u8], u32, u32, usize) -> bool;
pub type HudSamplePtsHook = fn(&[u8], u32, u32, usize, u64) -> bool;

static HUD_SAMPLE_HOOK: std::sync::RwLock<Option<HudSampleHook>> = std::sync::RwLock::new(None);
static HUD_SAMPLE_PTS_HOOK: std::sync::RwLock<Option<HudSamplePtsHook>> =
    std::sync::RwLock::new(None);

pub fn register_hud_sample_hook(hook: HudSampleHook) {
    if let Ok(mut guard) = HUD_SAMPLE_HOOK.write() {
        *guard = Some(hook);
    }
}

pub fn register_hud_sample_pts_hook(hook: HudSamplePtsHook) {
    if let Ok(mut guard) = HUD_SAMPLE_PTS_HOOK.write() {
        *guard = Some(hook);
    }
}

pub(crate) fn dispatch_hud_sample(nv12: &[u8], width: u32, height: u32, pitch: usize) {
    let hook_opt = HUD_SAMPLE_HOOK.read().ok().and_then(|g| *g);
    if let Some(hook) = hook_opt {
        let _ = hook(nv12, width, height, pitch);
    } else {
        let _ = crate::games::publish_nv12_hud_sample_strided(nv12, width, height, pitch);
    }
}

pub(crate) fn dispatch_hud_sample_at(
    nv12: &[u8],
    width: u32,
    height: u32,
    pitch: usize,
    frame_pts_ms: u64,
) -> bool {
    let pts_hook_opt = HUD_SAMPLE_PTS_HOOK.read().ok().and_then(|g| *g);
    if let Some(hook) = pts_hook_opt {
        hook(nv12, width, height, pitch, frame_pts_ms)
    } else {
        crate::games::publish_nv12_hud_sample_strided_at(
            nv12,
            width,
            height,
            pitch,
            frame_pts_ms,
        )
    }
}


pub mod window_context;
pub use window_context::*;

#[cfg(windows)]
pub mod dxgi;
#[cfg(windows)]
pub use dxgi::*;

#[cfg(windows)]
pub mod h264_encoder;
#[cfg(windows)]
pub use h264_encoder::*;

#[cfg(windows)]
pub mod h264_decoder;
#[cfg(windows)]
pub use h264_decoder::*;
