//! Android platform services shared by the capture, audio and UI code.
//!
//! This module is glue around the Java runtime: the `JavaVM` handle, the
//! current `Activity`, and the MediaProjection consent request. The actual
//! capture and encode live in
//! [`crate::recorder::engine::capture::android`].
//!
//! ## Why there is any Java at all
//!
//! Screen capture needs the user to approve a system dialog, and the answer
//! arrives in `onActivityResult`. Neither the `android-activity` glue crate
//! used by winit nor `android.app.NativeActivity` forwards activity results to
//! native code, so one small class (`app.clotch.CaptureRequest`, subclassed by
//! `app.clotch.ClotchActivity`) starts the request and parks the result until
//! native code collects it. Nothing else in the app is Java.

#![cfg(target_os = "android")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use jni::objects::{Global, JObject, JValue};
use jni::sys::jobject;
use jni::objects::JObjectArray;
use jni::{jni_sig, jni_str, Env, JavaVM};

static VM: OnceLock<JavaVM> = OnceLock::new();
static ACTIVITY: OnceLock<Global<JObject<'static>>> = OnceLock::new();

/// Registers the runtime handles. Called once from `android_main`.
pub fn init(vm: JavaVM, activity: Global<JObject<'static>>) {
    let _ = VM.set(vm);
    let _ = ACTIVITY.set(activity);
}

fn vm() -> Option<&'static JavaVM> {
    VM.get()
}

/// Runs `f` on a thread attached to the JVM, returning its result.
///
/// Worker threads start out unattached, so anything that touches Java from the
/// capture or audio thread has to come through here.
pub fn call<R>(f: impl FnOnce(&mut Env<'_>) -> R) -> Result<R, String> {
    let vm = vm().ok_or_else(|| "Android runtime not initialised".to_string())?;
    let mut slot: Option<R> = None;
    vm.attach_current_thread::<_, _, jni::errors::Error>(|env| {
        slot = Some(f(env));
        Ok(())
    })
    .map_err(|e| format!("attach to JVM failed: {e}"))?;
    slot.ok_or_else(|| "JVM callback did not run".to_string())
}

/// Runs `f` with the Activity, on a JVM-attached thread.
pub fn with_activity<R>(f: impl FnOnce(&mut Env<'_>, &JObject<'_>) -> R) -> Result<R, String> {
    let activity = ACTIVITY
        .get()
        .ok_or_else(|| "activity not registered".to_string())?;
    call(|env| f(env, activity.as_obj()))
}

/// Builds a global reference from a raw activity pointer.
///
/// The pointer comes from `AndroidApp::activity_as_ptr`, which is only valid on
/// the main thread, so this runs at startup before the UI loop begins.
pub fn global_from_raw(
    vm: &JavaVM,
    raw: jni::sys::jobject,
) -> Result<Global<JObject<'static>>, String> {
    if raw.is_null() {
        return Err("activity pointer was null".to_string());
    }
    let mut slot: Option<Global<JObject<'static>>> = None;
    vm.attach_current_thread::<_, _, jni::errors::Error>(|env| {
        let obj = unsafe { JObject::from_raw(env, raw) };
        slot = env.new_global_ref(obj).ok();
        Ok(())
    })
    .map_err(|e| format!("attaching for activity ref failed: {e}"))?;
    slot.ok_or_else(|| "could not create a global reference for the activity".to_string())
}

/// Turns a raw local `jobject` into a global reference that outlives the frame.
pub fn global(env: &mut Env<'_>, obj: jobject) -> Result<Global<JObject<'static>>, String> {
    if obj.is_null() {
        return Err("null object".to_string());
    }
    let local = unsafe { JObject::from_raw(env, obj) };
    env.new_global_ref(local)
        .map_err(|e| format!("global ref failed: {e}"))
}

/// Whether a consent dialog is currently on screen.
static REQUEST_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Shows the system screen-capture permission dialog.
///
/// Returns immediately; the answer is collected later with [`poll_consent`].
pub fn request_screen_capture() -> Result<(), String> {
    if REQUEST_IN_FLIGHT.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    let res = with_activity(|env, activity| -> Result<(), String> {
        let cls = env
            .find_class(jni_str!("app/clotch/CaptureRequest"))
            .map_err(|e| format!("find CaptureRequest: {e}"))?;
        env.call_static_method(
            cls,
            jni_str!("requestCapture"),
            jni_sig!("(Landroid/app/Activity;)Z"),
            &[JValue::Object(activity)],
        )
        .map_err(|e| format!("requestCapture: {e}"))?;
        Ok(())
    });
    match res {
        // Already pending, or the call failed; either way the caller polls.
        Ok(_) => Ok(()),
        Err(e) => {
            REQUEST_IN_FLIGHT.store(false, Ordering::Release);
            Err(e)
        }
    }
}

/// The outcome of a consent request.
pub enum Consent {
    /// Still waiting for the user.
    Pending,
    /// Approved, carrying the projection result intent.
    Granted(Global<JObject<'static>>),
    /// Declined, or the request could not be made.
    Denied,
}

/// Collects the consent answer if the user has given one.
pub fn poll_consent() -> Consent {
    let answer = call(|env| -> Option<Consent> {
        let cls = env.find_class(jni_str!("app/clotch/CaptureRequest")).ok()?;
        let out = env
            .call_static_method(cls, jni_str!("takeResult"), jni_sig!("()[Ljava/lang/Object;"), &[])
            .ok()?
            .l()
            .ok()?;
        if out.is_null() {
            return None;
        }
        let arr = env
            .cast_local::<JObjectArray<JObject>>(out)
            .map_err(|e| eprintln!("[ANDROID] consent array: {e}"))
            .ok()?;
        // [Integer resultCode, Intent data-or-null]
        let code_obj = arr.get_element(env, 0).ok()?;
        let result_code = env
            .call_method(&code_obj, jni_str!("intValue"), jni_sig!("()I"), &[])
            .ok()?
            .i()
            .ok()?;
        let data_obj = arr.get_element(env, 1).ok()?;
        if result_code != -1 {
            // Activity.RESULT_OK == -1
            return Some(Consent::Denied);
        }
        if data_obj.is_null() {
            return Some(Consent::Denied);
        }
        let intent = env.new_global_ref(data_obj).ok()?;
        Some(Consent::Granted(intent))
    });

    match answer {
        Ok(Some(c)) => {
            if !matches!(c, Consent::Pending) {
                REQUEST_IN_FLIGHT.store(false, Ordering::Release);
            }
            c
        }
        _ => Consent::Pending,
    }
}

/// Builds a `MediaProjection` from a granted consent intent.
pub fn media_projection(intent: &Global<JObject<'static>>) -> Result<Global<JObject<'static>>, String> {
    with_activity(|env, activity| -> Result<Global<JObject<'static>>, String> {
        let cls = env
            .find_class(jni_str!("app/clotch/CaptureRequest"))
            .map_err(|e| format!("find CaptureRequest: {e}"))?;
        let projection = env
            .call_static_method(
                cls,
                jni_str!("projectionFrom"),
                jni_sig!("(Landroid/app/Activity;ILandroid/content/Intent;)Landroid/media/projection/MediaProjection;"),
                &[
                    JValue::Object(activity),
                    JValue::Int(-1),
                    JValue::Object(intent.as_obj()),
                ],
            )
            .map_err(|e| format!("projectionFrom: {e}"))?
            .l()
            .map_err(|e| format!("projection result: {e}"))?;
        if projection.is_null() {
            return Err("projectionFrom returned null".to_string());
        }
        env.new_global_ref(projection)
            .map_err(|e| format!("projection global ref: {e}"))
    })?
}

/// An active screen mirror, kept alive until dropped.
///
/// Holding this is what keeps the system "screen is being recorded" indicator
/// up; dropping it releases the virtual display and the projection.
pub struct Started {
    display: Global<JObject<'static>>,
    projection: Global<JObject<'static>>,
}

impl Started {
    /// Stops mirroring. Called explicitly so the order is obvious at shutdown;
    /// dropping does the same thing.
    pub fn stop(&mut self) {
        let _ = call(|env| {
            let _ = env.call_method(self.display.as_obj(), jni_str!("release"), jni_sig!("()V"), &[]);
            let _ = env.call_method(self.projection.as_obj(), jni_str!("stop"), jni_sig!("()V"), &[]);
        });
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        if !self.display.is_null() {
            let _ = call(|env| {
                let _ = env.call_method(self.display.as_obj(), jni_str!("release"), jni_sig!("()V"), &[]);
            });
        }
        if !self.projection.is_null() {
            let _ = call(|env| {
                let _ = env.call_method(self.projection.as_obj(), jni_str!("stop"), jni_sig!("()V"), &[]);
            });
        }
    }
}

/// Creates a `MediaProjection`-backed `VirtualDisplay` rendering into `surface`.
///
/// Taking a `NativeWindow` rather than a `jobject` keeps the JNI call and the
/// `ANativeWindow_toSurface` conversion in one place. `density_dpi` only affects
/// how the system scales the mirrored content.
pub fn start_virtual_display(
    intent: &Global<JObject<'static>>,
    surface: &ndk::native_window::NativeWindow,
    name: &str,
    width: u32,
    height: u32,
    density_dpi: i32,
) -> Result<Started, String> {
    let projection = media_projection(intent)?;

    let display = call(|env| -> Result<Global<JObject<'static>>, String> {
        // Hand the native window to Java as a Surface. The Surface ref is a
        // local frame reference and only needs to outlive this call, because
        // VirtualDisplay keeps its own reference.
        let surface_obj = unsafe {
            // `jni` and `ndk-sys` each declare their own JNIEnv pointer type, so
            // the pointer is cast between them rather than passed through.
            let raw = surface.to_surface(env.get_raw() as *mut _);
            JObject::from_raw(env, raw)
        };
        let name_str = env
            .new_string(name)
            .map_err(|e| format!("new_string: {e}"))?;
        let display = env
            .call_method(
                projection.as_obj(),
                jni_str!("createVirtualDisplay"),
                jni_sig!("(Ljava/lang/String;IIIILandroid/view/Surface;Landroid/hardware/display/VirtualDisplay$Callback;Landroid/os/Handler;)Landroid/hardware/display/VirtualDisplay;"),
                &[
                    JValue::Object(&name_str),
                    JValue::Int(width as i32),
                    JValue::Int(height as i32),
                    JValue::Int(density_dpi),
                    // VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR
                    JValue::Int(0x10),
                    JValue::Object(&surface_obj),
                    JValue::Object(&JObject::null()),
                    JValue::Object(&JObject::null()),
                ],
            )
            .map_err(|e| format!("createVirtualDisplay: {e}"))?
            .l()
            .map_err(|e| format!("createVirtualDisplay result: {e}"))?;
        if display.is_null() {
            return Err("createVirtualDisplay returned null".to_string());
        }
        env.new_global_ref(display)
            .map_err(|e| format!("virtual display global ref: {e}"))
    })??;

    Ok(Started { display, projection })
}

/// Opens a folder in the system file manager.
///
/// Android has no "open directory" equivalent of a desktop file manager call,
/// so this asks the DocumentsUI provider for the matching document URI. It is
/// best-effort: phones without a directory browser simply get `false` and the
/// caller keeps its toast as the only feedback.
pub fn open_folder(path: &std::path::Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("ClotchClips")
        .to_string();
    let uri = format!(
        "content://com.android.externalstorage.documents/document/primary%3A{}",
        name
    );
    with_activity(|env, activity| -> bool {
        let action = match env.new_string("android.intent.action.VIEW") {
            Ok(s) => s,
            Err(_) => return false,
        };
        let uri_j = match env.new_string(&uri) {
            Ok(s) => s,
            Err(_) => return false,
        };
        let uri_obj = match env.call_static_method(
            jni_str!("android/net/Uri"),
            jni_str!("parse"),
            jni_sig!("(Ljava/lang/String;)Landroid/net/Uri;"),
            &[JValue::Object(&uri_j)],
        ) {
            Ok(v) => match v.l() {
                Ok(o) => o,
                Err(_) => return false,
            },
            Err(_) => return false,
        };
        let intent = match env.new_object(
            jni_str!("android/content/Intent"),
            jni_sig!("(Ljava/lang/String;Landroid/net/Uri;)V"),
            &[JValue::Object(&action), JValue::Object(&uri_obj)],
        ) {
            Ok(i) => i,
            Err(_) => return false,
        };
        // FLAG_ACTIVITY_NEW_TASK: the call may not come from an Activity context.
        let _ = env.call_method(
            &intent,
            jni_str!("addFlags"),
            jni_sig!("(I)Landroid/content/Intent;"),
            &[JValue::Int(0x1000_0000)],
        );
        env.call_method(
            activity,
            jni_str!("startActivity"),
            jni_sig!("(Landroid/content/Intent;)V"),
            &[JValue::Object(&intent)],
        )
        .is_ok()
    })
    .unwrap_or(false)
}

/// The app's private, persistent directory (`Context.getFilesDir`).
///
/// This is where clips belong. The cache directory must not be used: Android
/// deletes it under storage pressure and the user cannot recover from that, so
/// recordings would disappear without any error.
pub fn files_dir() -> Option<std::path::PathBuf> {
    let res = with_activity(|env, activity| -> Option<String> {
        let path = env
            .call_method(
                activity,
                jni_str!("getFilesDir"),
                jni_sig!("()Ljava/io/File;"),
                &[],
            )
            .ok()?
            .l()
            .ok()?;
        let abs = env
            .call_method(&path, jni_str!("getAbsolutePath"), jni_sig!("()Ljava/lang/String;"), &[])
            .ok()?
            .l()
            .ok()?;
        let java_str = env.cast_local::<jni::objects::JString>(abs).ok()?;
        env.get_string(&java_str).ok().map(|s| s.into())
    });
    res.ok().flatten().map(std::path::PathBuf::from)
}

/// Display density as a scale factor: 1.0 means 160 dpi.
///
/// egui works in points, and a point is meant to be a physical size rather than
/// a pixel, so the UI has to be scaled by this on Android. Without it a 1080p
/// phone reports 1080 points wide and every row is drawn at a third of the
/// size it should be.
pub fn density_scale() -> f32 {
    let (_, _, dpi) = display_metrics();
    if dpi <= 0 {
        return 1.0;
    }
    (dpi as f32 / 160.0).clamp(0.75, 4.0)
}

/// Height of the navigation bar (gesture pill or buttons), in physical pixels.
pub fn nav_bar_height_px() -> i32 {
    // `navigation_bar_height` is not a public resource on every version, so a
    // failure here just means no extra padding rather than a wrong layout.
    let res = with_activity(|env, activity| -> Option<i32> {
        let resources = env
            .call_method(
                activity,
                jni_str!("getResources"),
                jni_sig!("()Landroid/content/res/Resources;"),
                &[],
            )
            .ok()?
            .l()
            .ok()?;
        let name = env.new_string("navigation_bar_height").ok()?;
        let kind = env.new_string("dimen").ok()?;
        let pkg = env.new_string("android").ok()?;
        let id = env
            .call_method(
                &resources,
                jni_str!("getIdentifier"),
                jni_sig!("(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I"),
                &[JValue::from(&name), JValue::from(&kind), JValue::from(&pkg)],
            )
            .ok()?
            .i()
            .ok()?;
        if id <= 0 {
            return None;
        }
        env.call_method(
            &resources,
            jni_str!("getDimensionPixelSize"),
            jni_sig!("(I)I"),
            &[JValue::from(id)],
        )
        .ok()?
        .i()
        .ok()
    });
    res.ok().flatten().unwrap_or(0)
}

/// Height of the status bar, in physical pixels.
///
/// The app is drawn edge to edge so the recording preview can fill the screen,
/// which means content would otherwise start underneath the status bar.
pub fn status_bar_height_px() -> i32 {
    let res = with_activity(|env, activity| -> Option<i32> {
        let resources = env
            .call_method(
                activity,
                jni_str!("getResources"),
                jni_sig!("()Landroid/content/res/Resources;"),
                &[],
            )
            .ok()?
            .l()
            .ok()?;
        // The strings have to be made before the call: building them inline
        // would borrow `env` again while `call_method` already holds it.
        let name = env.new_string("status_bar_height").ok()?;
        let kind = env.new_string("dimen").ok()?;
        let pkg = env.new_string("android").ok()?;
        let id = env
            .call_method(
                &resources,
                jni_str!("getIdentifier"),
                jni_sig!("(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I"),
                &[
                    JValue::from(&name),
                    JValue::from(&kind),
                    JValue::from(&pkg),
                ],
            )
            .ok()?
            .i()
            .ok()?;
        if id <= 0 {
            return None;
        }
        env.call_method(
            &resources,
            jni_str!("getDimensionPixelSize"),
            jni_sig!("(I)I"),
            &[JValue::from(id)],
        )
        .ok()?
        .i()
        .ok()
    });
    res.ok().flatten().unwrap_or(0)
}

/// Screen size and density, read from the Activity's resources.
pub fn display_metrics() -> (i32, i32, i32) {
    let res = with_activity(|env, activity| -> Option<(i32, i32, i32)> {
        let res = env
            .call_method(activity, jni_str!("getResources"), jni_sig!("()Landroid/content/res/Resources;"), &[])
            .ok()?
            .l()
            .ok()?;
        let dm = env
            .call_method(
                &res,
                jni_str!("getDisplayMetrics"),
                jni_sig!("()Landroid/util/DisplayMetrics;"),
                &[],
            )
            .ok()?
            .l()
            .ok()?;
        let w = env
            .get_field(&dm, jni_str!("widthPixels"), jni_sig!("I"))
            .ok()
            .and_then(|v| v.i().ok())
            .unwrap_or(0);
        let h = env
            .get_field(&dm, jni_str!("heightPixels"), jni_sig!("I"))
            .ok()
            .and_then(|v| v.i().ok())
            .unwrap_or(0);
        let dpi = env
            .get_field(&dm, jni_str!("densityDpi"), jni_sig!("I"))
            .ok()
            .and_then(|v| v.i().ok())
            .unwrap_or(0);
        Some((w, h, if dpi > 0 { dpi } else { 320 }))
    });
    // Fall back to 720p when the activity is not ready yet.
    res.ok().flatten().unwrap_or((1280, 720, 320))
}
