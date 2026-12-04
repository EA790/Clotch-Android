//! The command surface the native Android UI calls into.
//!
//! Android's UI is Java (see `android/java/app/clotch`), so the platform boundary
//! flipped: instead of the Rust UI calling Java helpers, Java calls Rust for
//! clips, settings and stats. This module is that boundary and nothing more — it
//! owns no UI state and does no drawing.
//!
//! ## Shape of the API
//!
//! Everything degrades to a string, because crossing JNI with complex types
//! costs more than it saves. Clips and stats are JSON produced by the same
//! `serde` types the desktop build uses, so the two front ends cannot disagree
//! about what a clip or a stat is. Settings are read as a JSON object and
//! written through [`UiBridge::apply_setting_by_path`], the single validated
//! setter the desktop settings page already uses.
//!
//! Errors return a JSON object with an `error` field rather than throwing:
//! a settings typo should show a toast, not kill the activity.
//!
//! ## Initialisation order
//!
//! Java calls `nativeInit` from `Application.onCreate` with the directory the
//! linker unpacked `libheavi.so` into. The engine is built there and published
//! in [`CORE`]; every later call runs on a JVM-attached thread and only reads
//! that handle.

#![cfg(target_os = "android")]

use std::sync::{Arc, OnceLock};

use jni::objects::{JClass, JObject, JString};
use jni::sys::{jboolean, jint};
use jni::{jni_sig, jni_str, Env};
use serde_json::json;

use crate::bridge::UiBridge;
use crate::core::RecorderConfig;
use crate::games;
use crate::platform::android::bridge;
use crate::recorder::Recorder;

/// Everything that outlives a single call, built once at startup.
struct Core {
    bridge: Arc<UiBridge>,
    config: Arc<std::sync::RwLock<RecorderConfig>>,
    /// Kept alive for the process lifetime: the reader thread feeds the engine
    /// and writes metadata, so dropping the handle would stop recording.
    _reader: tokio::task::JoinHandle<()>,
    _rt: tokio::runtime::Runtime,
    _recorder: Recorder,
}

static CORE: OnceLock<Core> = OnceLock::new();

fn core() -> Option<&'static Core> {
    CORE.get()
}

/// Copies `s` into a Java string. `null` on failure, which Java reads as "".
fn to_java(env: &mut Env<'_>, s: &str) -> jni::sys::jstring {
    match env.new_string(s) {
        Ok(js) => js.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Reads a Java string argument, treating `null` as empty.
fn from_java(env: &mut Env<'_>, s: &JString<'_>) -> String {
    env.get_string(s)
        .ok()
        .map(|chars| chars.into())
        .unwrap_or_default()
}

/// Registers the JVM as soon as the library is loaded.
///
/// `JNI_OnLoad` runs before any Activity exists, which is exactly what capture
/// needs: it lets Java reach Rust even if the Rust side never saw an
/// `android_main` (there is none any more, the APK has no NativeActivity).
#[unsafe(no_mangle)]
pub extern "system" fn JNI_OnLoad(
    vm: *mut jni::sys::JavaVM,
    _reserved: *mut std::ffi::c_void,
) -> jni::sys::jint {
    if vm.is_null() {
        return -1;
    }
    let vm = unsafe { jni::JavaVM::from_raw(vm) };
    bridge::set_vm(vm);
    // JNI_VERSION_1_6: every Android release since 8.0 accepts it.
    0x0001_0006
}

/// Builds the engine. Called once, from `Application.onCreate`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeInit(
    mut env: Env<'_>,
    _class: JClass<'_>,
    native_lib_dir: JString<'_>,
) {
    let lib_dir = from_java(&mut env, &native_lib_dir);
    let _ = init_core(lib_dir);
}

/// Starts the runtime, event reader and recorder.
///
/// Split out so it can be unit-reasoned about: the JNI wrapper above only
/// converts types.
fn init_core(native_lib_dir: String) -> Result<(), String> {
    if CORE.get().is_some() {
        return Ok(());
    }
    unsafe {
        // Loading a library that depends on libc++_shared from Java does not put
        // that library's directory on the linker's search path for *subsequent*
        // dlopen calls, so point the loader at the unpacked directory first.
        if !native_lib_dir.is_empty() {
            std::env::set_var("LD_LIBRARY_PATH", format!("{native_lib_dir}:{}", std::env::var("LD_LIBRARY_PATH").unwrap_or_default()));
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .thread_name("clotch-rt")
        .worker_threads(2)
        .max_blocking_threads(4)
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    let _guard = rt.enter();

    let token = uuid::Uuid::new_v4().to_string();
    let reader = games::all(token).map_err(|e| format!("event reader: {e}"))?;
    let engine_events = reader.subscribe();
    let engine_sink = reader.sink("system", "engine");
    let ui_sink = reader.sink("system", "gui");

    let cfg = RecorderConfig::load();
    let recorder = Recorder::with_sink(cfg, engine_events, engine_sink);
    let config = recorder.shared_config();
    let ui_bridge = UiBridge::from_shared(config.clone(), Some(ui_sink));

    // Cancellation only matters at shutdown, which the process handles itself,
    // so the token is parked for the lifetime of the app.
    let cancel = tokio_util::sync::CancellationToken::new();
    std::mem::forget(cancel.clone());
    let reader_handle = reader.spawn(cancel);

    let _ = CORE.set(Core {
        bridge: Arc::new(ui_bridge),
        config,
        _reader: reader_handle,
        _rt: rt,
        _recorder: recorder,
    });
    Ok(())
}

/// One clip in the shape `ClipsAdapter` expects.
fn clip_json(item: &crate::clips::ClipItem) -> serde_json::Value {
    json!({
        "id": item.id,
        "title": item.display_title,
        "game": item.game,
        "tag": item.tag,
        "date": item.date_label,
        "duration": item.duration_label,
        "kills": item.kills,
        "favorite": item.favorite,
        "hasAudio": item.has_separate_stems,
        "thumb": item.thumb_path.to_string_lossy(),
    })
}

/// All clips currently in the library, newest first.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeClipsJson(
    mut env: Env<'_>,
    _class: JClass<'_>,
) -> jni::sys::jstring {
    let body = match core() {
        Some(core) => {
            let dir = core.bridge.resolve_active_clips_dir();
            let clips = crate::clips::library::scan_clips_directory_worker(&dir);
            let rows: Vec<_> = clips.iter().map(clip_json).collect();
            serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_string())
        }
        None => "[]".to_string(),
    };
    to_java(&mut env, &body)
}

/// Where finished recordings are kept, for the Settings row.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeClipsDir(
    mut env: Env<'_>,
    _class: JClass<'_>,
) -> jni::sys::jstring {
    let dir = core()
        .map(|c| c.bridge.resolve_active_clips_dir())
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    to_java(&mut env, &dir)
}

/// Library summary for the Stats tab.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeStatsJson(
    mut env: Env<'_>,
    _class: JClass<'_>,
    days: jint,
) -> jni::sys::jstring {
    let days = days.max(1) as u32;
    let body = match core() {
        Some(core) => {
            let summary = core.bridge.query_local_stats_summary(days, None);
            let clips = core.bridge.resolve_active_clips_dir();
            let clip_count = crate::clips::library::scan_clips_directory_worker(&clips).len();
            let mut games: Vec<_> = summary
                .per_game
                .values()
                .filter(|g| g.matches_played > 0)
                .map(|g| {
                    json!({
                        "name": g.game,
                        "matches": g.matches_played,
                        "kills": g.kills,
                        "deaths": g.deaths,
                        "winRate": g.win_rate_pct,
                    })
                })
                .collect();
            games.sort_by(|a, b| {
                b["matches"]
                    .as_u64()
                    .cmp(&a["matches"].as_u64())
            });
            json!({
                "matches": summary.total_matches,
                "wins": summary.wins,
                "losses": summary.losses,
                "kills": summary.total_kills,
                "deaths": summary.total_deaths,
                "kd": summary.overall_kd,
                "winRate": summary.win_rate_pct,
                "clips": clip_count,
                "games": games,
            })
            .to_string()
        }
        None => json!({ "matches": 0, "wins": 0, "losses": 0, "kills": 0,
                        "deaths": 0, "kd": 0.0, "winRate": 0.0, "clips": 0,
                        "games": [] })
            .to_string(),
    };
    to_java(&mut env, &body)
}

/// Current settings, as the flat object the Settings tab renders.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeSettingsJson(
    mut env: Env<'_>,
    _class: JClass<'_>,
) -> jni::sys::jstring {
    let body = match core() {
        Some(core) => settings_json(core),
        None => "{}".to_string(),
    };
    to_java(&mut env, &body)
}

fn settings_json(core: &Core) -> String {
    let cfg = match core.config.read() {
        Ok(c) => c.clone(),
        Err(p) => p.into_inner().clone(),
    };
    json!({
        "quality": quality_label(&cfg),
        "fps": cfg.fps.as_u32(),
        "audio": audio_label(&cfg),
        "micMuted": cfg.mic_muted,
        "separateAudio": cfg.separate_audio_tracks,
        "autoDetect": cfg.auto_clip_visual_detection,
        "discord": core.bridge.discord_rpc_enabled(),
        "publishFolder": cfg.storage.publish_folder,
        "bufferMins": (cfg.buffer_duration_secs / 60).max(1),
        "dark": core.bridge.appearance_mode().eq_ignore_ascii_case("dark"),
        "clipsDir": core.bridge.resolve_active_clips_dir().to_string_lossy(),
    })
    .to_string()
}

/// Applies one setting. Returns `{"ok":true}` or `{"error":"..."}`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeSetSetting(
    mut env: Env<'_>,
    _class: JClass<'_>,
    path: JString<'_>,
    value: JString<'_>,
) -> jni::sys::jstring {
    let path = from_java(&mut env, &path);
    let value = from_java(&mut env, &value);
    let body = match core() {
        None => json!({ "error": "engine not started" }).to_string(),
        Some(core) => match apply_setting(core, &path, &value) {
            Ok(()) => json!({ "ok": true }).to_string(),
            Err(e) => json!({ "error": e }).to_string(),
        },
    };
    to_java(&mut env, &body)
}

/// A narrow, explicit set of settings rather than a free-form path.
///
/// `apply_setting_by_path` exists for scripts and accepts several aliases per
/// setting; passing raw UI values straight through it would mean the phone's
/// controls are only as correct as its spellings. Each arm here reads like the
/// row it came from, and unsupported names fail loudly.
fn apply_setting(core: &Core, path: &str, value: &str) -> Result<(), String> {
    match path {
        "quality" => core
            .bridge
            .update_and_save_config(|c| {
                if let Some(q) = crate::recorder::Quality::parse_str(value) {
                    c.quality = q;
                }
            })
            .map(|_| ())
            .map_err(|e| e.to_string()),
        "fps" => core
            .bridge
            .update_and_save_config(|c| c.fps = crate::recorder::Fps::from_u32(value.parse().unwrap_or(60)))
            .map(|_| ())
            .map_err(|e| e.to_string()),
        "audio" => core
            .bridge
            .update_and_save_config(|c| c.audio = audio_mode(value))
            .map(|_| ())
            .map_err(|e| e.to_string()),
        "bufferMins" => core
            .bridge
            .update_and_save_config(|c| {
                let mins: u64 = value.parse().unwrap_or(2).clamp(1, 30);
                c.buffer_duration_secs = mins * 60;
            })
            .map(|_| ())
            .map_err(|e| e.to_string()),
        "micMuted" => core
            .bridge
            .update_and_save_config(|c| c.mic_muted = parse_bool(value))
            .map(|_| ())
            .map_err(|e| e.to_string()),
        "separateAudio" => core
            .bridge
            .update_and_save_config(|c| c.separate_audio_tracks = parse_bool(value))
            .map(|_| ())
            .map_err(|e| e.to_string()),
        "autoDetect" => core
            .bridge
            .set_auto_clip_visual_detection(parse_bool(value))
            .map(|_| ())
            .map_err(|e| e.to_string()),
        "discord" => core
            .bridge
            .set_discord_rpc_enabled(parse_bool(value))
            .map(|_| ())
            .map_err(|e| e.to_string()),
        "publishFolder" => core
            .bridge
            .update_and_save_config(|c| {
                c.storage.publish_folder = value.trim().trim_matches('/').to_string()
            })
            .map(|_| ())
            .map_err(|e| e.to_string()),
        "dark" => core
            .bridge
            .set_appearance_mode(if parse_bool(value) { "dark" } else { "light" })
            .map(|_| ())
            .map_err(|e| e.to_string()),
        other => Err(format!("unsupported setting {other}")),
    }
}

fn parse_bool(v: &str) -> bool {
    matches!(v.trim(), "1" | "true" | "on" | "yes")
}

fn audio_mode(v: &str) -> crate::recorder::AudioMode {
    use crate::recorder::AudioMode;
    match v {
        "game" => AudioMode::SystemOnly,
        "mic" => AudioMode::MicOnly,
        "none" => AudioMode::None,
        _ => AudioMode::Both,
    }
}

fn audio_label(cfg: &RecorderConfig) -> &'static str {
    use crate::recorder::AudioMode;
    match cfg.audio {
        AudioMode::SystemOnly => "game",
        AudioMode::MicOnly => "mic",
        AudioMode::None => "none",
        AudioMode::Both => "both",
    }
}

fn quality_label(cfg: &RecorderConfig) -> &'static str {
    use crate::recorder::Quality;
    match cfg.quality {
        Quality::Low => "low",
        Quality::Medium => "medium",
        Quality::High => "high",
        Quality::Lossless => "lossless",
    }
}

/// "Save clip": asks the engine for the replay buffer around now.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeSaveReplay(
    _env: Env<'_>,
    _class: JClass<'_>,
) {
    if let Some(core) = core() {
        core.bridge.trigger_save_replay();
    }
}

/// Toggles mic mute, returning the new state so the switch can settle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeToggleMic(
    _env: Env<'_>,
    _class: JClass<'_>,
) -> jboolean {
    match core() {
        Some(core) => {
            core.bridge.toggle_mic_mute();
            !core.bridge.recorder_config().mic_muted
        }
        None => false,
    }
}

/// Deletes a clip and its thumbnail. Returns `{"ok":true}` or an error.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeDeleteClip(
    mut env: Env<'_>,
    _class: JClass<'_>,
    path: JString<'_>,
    thumb: JString<'_>,
) -> jni::sys::jstring {
    let path = from_java(&mut env, &path);
    let thumb = from_java(&mut env, &thumb);
    let body = match core() {
        None => json!({ "error": "engine not started" }).to_string(),
        Some(core) => {
            let video = std::path::PathBuf::from(&path);
            let thumb = if thumb.is_empty() {
                None
            } else {
                Some(std::path::Path::new(&thumb))
            };
            match core.bridge.trash_clip(&video, thumb) {
                Ok(()) => json!({ "ok": true }).to_string(),
                Err(e) => json!({ "error": e }).to_string(),
            }
        }
    };
    to_java(&mut env, &body)
}

/// Lets Java hand the Activity over once it exists, for the calls that need
/// one (starting the projection dialog, playing a clip).
///
/// The `JObject` is a local reference owned by the caller's frame, so it is
/// promoted to a global before being stored.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeAttachActivity(
    _env: Env<'_>,
    _class: JClass<'_>,
    activity: JObject<'_>,
) -> jboolean {
    let Some(vm) = bridge::vm_handle() else {
        return false;
    };
    match bridge::global_from_raw(&vm, activity.as_raw()) {
        Ok(global) => {
            bridge::set_activity(global);
            true
        }
        Err(_) => false,
    }
}

