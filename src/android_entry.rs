//! Android app bootstrap.
//!
//! Slint owns the event loop: the backend registers itself with
//! `slint::android::init`, which is the supported `android_main` entry point
//! for `android-activity` 0.6. The previous egui/eframe shell needed winit to
//! build a window and then hand it to eframe; Slint's Android backend does that
//! itself and skips a whole windowing stack on a phone.
//!
//! This also publishes the runtime handles the capture backend needs - the
//! `JavaVM` and the `Activity` - before any recording can be requested.

#![cfg(target_os = "android")]

use std::sync::{Arc, OnceLock};

use jni::JavaVM;

use crate::core::RecorderConfig;
use crate::games;
use crate::platform::android::bridge;
use crate::recorder::Recorder;
use crate::tracker::EventReader;

/// Handle to the runtime, so UI plumbing that needs to spawn a task can do so
/// without owning the runtime.
static RT: OnceLock<tokio::runtime::Handle> = OnceLock::new();

pub fn rt_handle() -> Option<tokio::runtime::Handle> {
    RT.get().cloned()
}

/// Entry point exported to the Android loader.
///
/// `#[unsafe(no_mangle)]` is required in edition 2021+ with the 2024 unsafe
/// attributes; the symbol name is what `android.app.NativeActivity` looks up.
#[unsafe(no_mangle)]
pub fn android_main(app: slint::android::AndroidApp) {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .thread_name("tokio-rt")
        .worker_threads(2)
        .max_blocking_threads(4)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[ANDROID] failed to start runtime: {e}");
            return;
        }
    };
    let _ = RT.set(rt.handle().clone());
    let _rt_guard = rt.enter();

    // Publish the JVM and Activity so the capture thread can reach Java. Both
    // are only valid on this thread, so they have to be captured here.
    match (app.vm_as_ptr(), app.activity_as_ptr()) {
        (vm_ptr, activity_ptr) if !vm_ptr.is_null() && !activity_ptr.is_null() => {
            let raw_vm = vm_ptr as *mut jni::sys::JavaVM;
            let vm = match unsafe { JavaVM::from_raw(raw_vm) } {
                Ok(vm) => vm,
                Err(e) => {
                    eprintln!("[ANDROID] JavaVM unavailable: {e}");
                    return;
                }
            };
            match bridge::global_from_raw(&vm, activity_ptr as jni::sys::jobject) {
                Ok(activity) => bridge::init(vm, activity),
                Err(e) => {
                    eprintln!("[ANDROID] activity unavailable: {e}");
                    return;
                }
            }
        }
        _ => {
            eprintln!("[ANDROID] missing JVM or activity handle");
            return;
        }
    }

    let token = uuid::Uuid::new_v4().to_string();
    let reader: EventReader = match games::all(token) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[ANDROID] event reader unavailable: {e}");
            return;
        }
    };

    // Take everything the UI needs from the reader before spawn() consumes it.
    let engine_events = reader.subscribe();
    let ui_events = reader.subscribe();
    let engine_sink = reader.sink("system", "engine");
    let ui_sink = reader.sink("system", "gui");

    let cfg = RecorderConfig::load();
    let recorder = Recorder::with_sink(cfg, engine_events, engine_sink);

    let cancel = tokio_util::sync::CancellationToken::new();
    let reader_handle = reader.spawn(cancel.clone());
    let _ = &reader_handle;

    // Reuse the recorder's shared config so the UI and the engine never diverge.
    let shared_config = recorder.shared_config();
    let ui_bridge = crate::bridge::UiBridge::from_shared(shared_config.clone(), Some(ui_sink));

    // The library root is whatever storage resolves to; the UI scans it and
    // shows clips, including ones published to Movies/Clotch.
    let clips_dir = ui_bridge.resolve_active_clips_dir();

    if let Err(e) = slint::android::init(app) {
        eprintln!("[ANDROID] Slint backend failed: {e}");
        return;
    }

    let ui = match crate::ui_slint::AppUi::build(
        Arc::new(ui_bridge),
        shared_config,
        clips_dir,
        ui_events,
    ) {
        Ok(ui) => ui,
        Err(e) => {
            eprintln!("[ANDROID] UI failed to start: {e}");
            return;
        }
    };

    if let Err(e) = ui.run() {
        eprintln!("[ANDROID] UI stopped: {e}");
    }

    cancel.cancel();
    drop(recorder);
}
