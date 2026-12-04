//! Publishing finished clips into the user's shared storage.
//!
//! Android gives an app one private directory and no filesystem path it may
//! write outside it. The visible `Movies` collection is owned by MediaStore, so
//! a clip becomes a normal file there by inserting a row and streaming bytes
//! into the Uri it hands back. [`export`] wraps that in the Java class
//! `app.clotch.ClipExport`.
//!
//! Recording still happens in the private directory: MediaProjection and the
//! encoder write at full speed without going through a content provider, and a
//! half-written row never appears in the Gallery. The copy runs once the clip
//! is final, off the UI thread.

#![cfg(target_os = "android")]

use std::path::Path;

use jni::objects::JString;
use jni::JValue;

/// Copies a finished clip to `Movies/Clotch`.
///
/// Returns the location as it should read in a toast, e.g.
/// `Movies/Clotch/Valorant Kill, Dec 04 13:55.mp4`.
///
/// Blocking: callers run this on a worker thread, never the UI thread.
pub fn export(path: &Path, folder: &str) -> Result<String, String> {
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return Err("clip has no file name".to_string());
    };
    // Sidecars and half-written parts must not be published.
    if file_name.ends_with(".part") || file_name.ends_with(".tmp") {
        return Err("clip is not finished".to_string());
    }
    let file_name = file_name.to_string();
    let source = path.to_string_lossy().to_string();
    let folder = folder.to_string();

    crate::platform::android::bridge::with_activity(|env, activity| -> Result<String, String> {
        let context = env
            .call_method(activity, jni::jni_str!("getApplicationContext"), jni::jni_sig!("()Landroid/content/Context;"), &[])
            .map_err(|e| format!("getApplicationContext: {e}"))?
            .l()
            .map_err(|e| format!("getApplicationContext result: {e}"))?;
        let source_j = env
            .new_string(&source)
            .map_err(|e| format!("source string: {e}"))?;
        let name_j = env
            .new_string(&file_name)
            .map_err(|e| format!("name string: {e}"))?;
        let folder_j = env
            .new_string(&folder)
            .map_err(|e| format!("folder string: {e}"))?;

        let result = env
            .call_static_method(
                jni::jni_str!("app/clotch/ClipExport"),
                jni::jni_str!("export"),
                jni::jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;"),
                &[
                    JValue::Object(&context),
                    JValue::Object(&source_j),
                    JValue::Object(&name_j),
                    JValue::Object(&folder_j),
                ],
            )
            .map_err(|e| format!("ClipExport.export: {e}"))?
            .l()
            .map_err(|e| format!("ClipExport.export result: {e}"))?;

        if result.is_null() {
            return Err("Android could not write to Movies/Clotch".to_string());
        }
        // `get_string` borrows from `env`, so own the bytes before returning.
        let text = env
            .cast_local::<JString>(result)
            .map_err(|e| format!("export result is not a string: {e}"))?;
        let owned = env
            .get_string(&text)
            .map(|v| String::from(v).into())
            .map_err(|e| format!("reading export result: {e}"))?;
        Ok(owned)
    })?
}

/// Publishes a clip in the background, reporting the outcome through `done`.
///
/// The exporter touches a content provider and can block on a slow volume, so
/// the caller gets a thread rather than a stall on the save path.
pub fn spawn_export(
    path: std::path::PathBuf,
    folder: String,
    done: impl FnOnce(Result<String, String>) + Send + 'static,
) {
    let _ = std::thread::Builder::new()
        .name("clotch-clip-export".to_string())
        .spawn(move || {
            done(export(&path, &folder));
        });
}

