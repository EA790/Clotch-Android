//! Library root.
//!
//! The desktop app is the `heavi` binary in `main.rs`. Android cannot launch a
//! binary: `android.app.NativeActivity` loads `libheavi.so` and looks up
//! `android_main` in it. Declaring the modules here as well lets the same source
//! be built as a `cdylib` for the APK, with `android_entry::android_main` as
//! the exported entry point.
//!
//! Module resolution is relative to the crate root's directory, so these paths
//! resolve to exactly the same files as the binary's declarations.

#![allow(warnings, clippy::all)]

pub mod audio;
#[cfg(target_os = "android")]
pub mod android_entry;
pub mod bridge;
pub mod clips;
pub mod core;
pub mod dev_probe;
pub mod editor;
pub mod games;
pub mod gui;
pub mod integrations;
pub mod platform;
pub mod recorder;
pub mod stats;
pub mod tracker;
