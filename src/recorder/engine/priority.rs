//! Thread priority helpers.
//!
//! The Windows implementation used `SetThreadPriority` and the MMCSS AVRT
//! APIs. Windows is built from a separate tree, so this module now holds
//! honest Linux/macOS no-ops with the same signatures.
//!
//! These are the correct default, not a placeholder: on Linux the equivalent
//! levers are `nice`/`setpriority` and realtime scheduling, which need
//! privileges the app does not have. Once the capture backend is in place,
//! thread priorities should be revisited together with PipeWire's own
//! real-time hints rather than bolted on here.

pub fn set_low_priority() {}

pub fn set_background_priority() -> bool {
    false
}

pub fn end_background_priority() {}

pub fn opt_out_of_throttling() {}

pub fn set_video_priority() {}
