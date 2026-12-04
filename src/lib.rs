//! Library root.
//!
//! The desktop app is the `heavi` binary in `main.rs`. Android cannot launch a
//! binary: the Activity loads `libheavi.so` and looks up
//! Java loads it and drives it through JNI (see
//! `platform::android::jni_api`). Declaring the modules here as well lets the
//! same source be built both ways.
//!
//! Module resolution is relative to the crate root's directory, so these paths
//! resolve to exactly the same files as the binary's declarations.

#![allow(warnings, clippy::all)]

pub mod audio;
pub mod bridge;
pub mod clips;
pub mod core;
pub mod dev_probe;
pub mod editor;
pub mod games;
/// The desktop front end. Android's UI is native Java; see
/// `android/java/app/clotch/MainActivity.java`.
#[cfg(not(target_os = "android"))]
pub mod gui;
pub mod integrations;
pub mod platform;
pub mod recorder;
pub mod stats;
pub mod tracker;
