//! Android app bootstrap.
//!
//! The Android counterpart of `fn main`. winit owns the Android entry point:
//! the app exports `android_main(app: AndroidApp)`, and eframe's `run_native`
//! builds the window inside that event loop.
//!
//! Scope note: this wires the app shell. Android capture, audio and encode are
//! not implemented yet, so a running APK shows the UI and the recorder reports
//! `recorder.platform_unsupported` when asked to record.

#![cfg(target_os = "android")]

use eframe::egui;

use crate::core::RecorderConfig;
use crate::games;
use crate::recorder::Recorder;
use crate::tracker::EventReader;

/// Entry point exported to the Android loader.
#[no_mangle]
pub fn android_main(_app: winit::platform::android::activity::AndroidApp) {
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
    let _rt_guard = rt.enter();

    // The GSI token only authenticates the localhost feed that Windows game
    // integrations use. Android has no such feed yet, but the reader needs a
    // token to construct, so a per-install random one is used.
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

    // Reuse the recorder's shared config so the UI and the engine never diverge.
    let ui_bridge = crate::bridge::UiBridge::from_shared(recorder.shared_config(), Some(ui_sink));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("Clotch"),
        ..Default::default()
    };

    if let Err(e) = eframe::run_native(
        "Clotch",
        options,
        Box::new(move |cc| {
            Ok(Box::new(crate::gui::ClotchGuiApp::new(
                cc, ui_bridge, ui_events,
            )))
        }),
    ) {
        eprintln!("[ANDROID] eframe exited: {e}");
    }

    cancel.cancel();
    let _ = reader_handle;
    drop(recorder);
}
