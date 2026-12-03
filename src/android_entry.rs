//! Android app bootstrap.
//!
//! The Android counterpart of `fn main`. winit owns the entry point: the
//! library exports `android_main(app: AndroidApp)`, and eframe's `run_native`
//! builds the window inside that event loop.
//!
//! This also publishes the runtime handles the capture backend needs - the
//! `JavaVM` and the `Activity` - before any recording can be requested.

#![cfg(target_os = "android")]

use eframe::egui;
use jni::objects::JObject;
use jni::JavaVM;

use crate::core::RecorderConfig;
use crate::games;
use crate::platform::android::bridge;
use crate::recorder::Recorder;
use crate::tracker::EventReader;

/// Entry point exported to the Android loader.
#[no_mangle]
pub fn android_main(app: winit::platform::android::activity::AndroidApp) {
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

    // Publish the JVM and Activity so the capture thread can reach Java. Both
    // pointers come from the running activity, which is why this happens here
    // rather than in a JNI_OnLoad hook: nothing else knows the Activity.
    unsafe {
        let vm_ptr = app.vm_as_ptr() as *mut jni::sys::JavaVM;
        if !vm_ptr.is_null() {
            let vm = JavaVM::from_raw(vm_ptr);
            let act_ptr = app.activity_as_ptr() as jni::sys::jobject;
            match bridge::global_from_raw(&vm, act_ptr) {
                Ok(activity) => bridge::init(vm, activity),
                Err(e) => eprintln!("[ANDROID] could not register activity: {e}"),
            }
        } else {
            eprintln!("[ANDROID] no JavaVM handle; capture will be unavailable");
        }
    }

    // The GSI token only authenticates the desktop game-state feed. Android has
    // no such feed yet, but the reader needs a token to construct, so a
    // per-install random one is used.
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
    let ui_bridge = crate::bridge::UiBridge::from_shared(recorder.shared_config(), Some(ui_sink));

    let options = eframe::NativeOptions {
        // winit panics without this on Android.
        android_app: Some(app),
        viewport: egui::ViewportBuilder::default().with_title("Clotch"),
        ..Default::default()
    };

    if let Err(e) = eframe::run_native(
        "Clotch",
        options,
        Box::new(move |cc| {
            // The window already reports the display density as its native
            // pixels-per-point, so egui's default zoom of 1.0 gives exactly
            // Android's idea of a dp: a 1600 px / 381 dpi screen is 378 points
            // wide and a control is as big as a finger expects.
            //
            // This used to call `set_pixels_per_point(density)` as well, which
            // multiplied the density by itself (381 dpi became 5.67 ppp), so the
            // window was treated as 158 points wide and every layout overflowed
            // the right edge.
            cc.egui_ctx.set_zoom_factor(1.0);
            #[cfg(debug_assertions)]
            eprintln!(
                "[CLOTCH] density: metrics={:?} ppp={}",
                bridge::display_metrics(),
                cc.egui_ctx.pixels_per_point()
            );

            Ok(Box::new(crate::gui::ClotchGuiApp::new(
                cc, ui_bridge, ui_events,
            )))
        }),
    ) {
        eprintln!("[ANDROID] eframe exited: {e}");
    }

    cancel.cancel();
    drop(recorder);
}
