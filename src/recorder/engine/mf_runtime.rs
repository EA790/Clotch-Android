//! Media Foundation runtime lived here on Windows.
//!
//! Windows is built from a separate tree, so this module keeps only the
//! cross-platform pieces: the detected-GPU bookkeeping used by the editor and
//! diagnostics, and no-op shims for the MF lifecycle functions that the rest of
//! the code still calls unconditionally.

use std::sync::atomic::{AtomicUsize, Ordering};

static DETECTED_GPU_VENDOR_ID: AtomicUsize = AtomicUsize::new(0);

pub fn record_detected_gpu_vendor(vendor_id: u32) {
    if vendor_id != 0 {
        DETECTED_GPU_VENDOR_ID.store(vendor_id as usize, Ordering::Relaxed);
    }
}

pub fn detected_gpu_vendor_id() -> u32 {
    DETECTED_GPU_VENDOR_ID.load(Ordering::Relaxed) as u32
}

/// Media Foundation no longer exists in this tree. Kept so call sites stay
/// identical; always succeeds.
pub fn ensure_mf_initialized() -> Result<(), String> {
    Ok(())
}

/// No-op: there is no Media Foundation to shut down.
pub fn shutdown_media_foundation() {}
