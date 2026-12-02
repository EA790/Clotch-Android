//! Platform-specific implementations.
//!
//! Desktop platforms use the modules under `crate::recorder::engine::capture`;
//! Android has its own capture, encode and audio path here because MediaCodec
//! and MediaProjection have no desktop equivalent.

#[cfg(target_os = "android")]
pub mod android;
