//! The command surface the native Android UI calls into.
//!
//! Android's UI is Java (see `android/java/app/clotch`), so the platform boundary
//! flipped: instead of the Rust UI calling Java helpers, Java calls Rust for
//! clips, settings, stats and Discord presence. This module is that boundary and
//! nothing more - it owns no UI state and does no drawing.
//!
//! ## Shape of the API
//!
//! Everything degrades to a string, because crossing JNI with complex types
//! costs more than it saves. Clips and stats are JSON produced by the same
//! `serde` types the desktop build uses, so the two front ends cannot disagree
//! about what a clip or a stat is.
//!
//! Errors return a JSON object with an `error` field rather than throwing:
//! a settings typo should show a toast, not kill the activity.
//!
//! ## Initialisation order
//!
//! Java calls `nativeInit` from `Application.onCreate` with the directory the
//! linker unpacked `libheavi.so` into. The engine is built there and published
//! in [`CORE`]; every later call only reads that handle.
//!
//! ## Why `EnvUnowned`
//!
//! jni 0.22 splits the JNI environment into `EnvUnowned`, which is what an
//! exported function actually receives, and `Env`, which is what the API takes.
//! Declaring a parameter as `Env` makes the crate read the incoming pointer as
//! its own struct, and the first call aborts on a misaligned-pointer panic.
#![cfg(target_os = "android")]

use std::sync::{Arc, OnceLock};

use jni::objects::{JClass, JObject, JString};
use jni::sys::{jboolean, jint};
use jni::errors::ThrowRuntimeExAndDefault;
use jni::EnvUnowned;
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
    /// Kept alive so presence keeps running; dropping the handle cancels it.
    _discord: crate::integrations::discord::DiscordPresenceHandle,
    _rt: tokio::runtime::Runtime,
    _recorder: Recorder,
}

static CORE: OnceLock<Core> = OnceLock::new();

fn core() -> Option<&'static Core> {
    CORE.get()
}

/// Copies `s` into a Java string. `null` on failure, which Java reads as "".
fn to_java(env: &mut jni::Env<'_>, s: &str) -> jni::sys::jstring {
    match env.new_string(s) {
        Ok(js) => js.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Reads a Java string argument, treating `null` as empty.
fn from_java(env: &mut jni::Env<'_>, s: &JString<'_>) -> String {
    env.get_string(s)
        .ok()
        .map(|chars| chars.into())
        .unwrap_or_default()
}

/// Registers the JVM as soon as the library is loaded.
///
/// `JNI_OnLoad` runs before any Activity exists, which is what capture needs:
/// the projection code can reach Java without a Rust UI owning the process.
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
pub extern "system" fn Java_app_clotch_NativeBridge_nativeInit<'caller>(
    mut unowned: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    native_lib_dir: JString<'caller>,
) {
    unowned
        .with_env(|env| -> jni::errors::Result<()> {
            let lib_dir = from_java(env, &native_lib_dir);
            if let Err(e) = init_core(lib_dir) {
                // A failed init still leaves the UI usable and empty; reporting
                // it here is better than aborting the process.
                eprintln!("[clotch] engine init failed: {e}");
            }
            Ok(())
        })
        .resolve_with::<jni::errors::LogContextErrorAndDefault, _>(|| "nativeInit".to_string());
}

/// Starts the runtime, event reader and recorder.
fn init_core(_native_lib_dir: String) -> Result<(), String> {
    if CORE.get().is_some() {
        return Ok(());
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

    // Presence is started here, not in a UI: Discord keeps one connection per
    // process, and starting it from the Activity would re-handshake on every
    // rotation.
    let discord_rx = reader.subscribe();
    let discord_cfg = crate::integrations::discord::DiscordConfig::from_env_and_file();
    let discord = crate::integrations::discord::start_discord_presence(discord_rx, discord_cfg);

    let cfg = RecorderConfig::load();
    let recorder = Recorder::with_sink(cfg, engine_events, engine_sink);
    let config = recorder.shared_config();
    let ui_bridge = UiBridge::from_shared(config.clone(), Some(ui_sink));

    // Cancellation only matters at shutdown, which the process handles itself.
    let cancel = tokio_util::sync::CancellationToken::new();
    std::mem::forget(cancel.clone());
    let reader_handle = reader.spawn(cancel);

    let _ = CORE.set(Core {
        bridge: Arc::new(ui_bridge),
        config,
        _reader: reader_handle,
        _discord: discord,
        _rt: rt,
        _recorder: recorder,
    });
    Ok(())
}

/// One clip in the shape `MainActivity`'s list expects.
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
        // Both paths are sent, because the player needs the video and the list
        // needs to be able to delete its thumbnail alongside it.
        "path": item.file_path.to_string_lossy(),
        "thumb": item.thumb_path.to_string_lossy(),
        "pending": item.is_pending,
    })
}

/// All clips currently in the library, newest first.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeClipsJson<'caller>(
    mut unowned: EnvUnowned<'caller>,
    _class: JClass<'caller>,
) -> jni::sys::jstring {
    unowned
        .with_env(|env| -> jni::errors::Result<jni::sys::jstring> {
            let body = match core() {
                Some(core) => {
                    let dir = core.bridge.resolve_active_clips_dir();
                    let clips = crate::clips::library::scan_clips_directory_worker(&dir);
                    let rows: Vec<_> = clips.iter().map(clip_json).collect();
                    serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_string())
                }
                None => "[]".to_string(),
            };
            Ok(to_java(env, &body))
        })
        .resolve_with::<jni::errors::LogContextErrorAndDefault, _>(|| "native call failed".to_string())
}

/// Where finished recordings are kept, for the Settings row.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeClipsDir<'caller>(
    mut unowned: EnvUnowned<'caller>,
    _class: JClass<'caller>,
) -> jni::sys::jstring {
    unowned
        .with_env(|env| -> jni::errors::Result<jni::sys::jstring> {
            let dir = core()
                .map(|c| c.bridge.resolve_active_clips_dir())
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            Ok(to_java(env, &dir))
        })
        .resolve_with::<jni::errors::LogContextErrorAndDefault, _>(|| "native call failed".to_string())
}

/// Library summary for the Stats tab.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeStatsJson<'caller>(
    mut unowned: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    days: jint,
) -> jni::sys::jstring {
    unowned
        .with_env(|env| -> jni::errors::Result<jni::sys::jstring> {
            let days = days.max(1) as u32;
            let body = match core() {
                Some(core) => {
                    let summary = core.bridge.query_local_stats_summary(days, None);
                    let dir = core.bridge.resolve_active_clips_dir();
                    let clip_count = crate::clips::library::scan_clips_directory_worker(&dir).len();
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
                    games.sort_by(|a, b| b["matches"].as_u64().cmp(&a["matches"].as_u64()));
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
            Ok(to_java(env, &body))
        })
        .resolve_with::<jni::errors::LogContextErrorAndDefault, _>(|| "native call failed".to_string())
}

/// Current settings, as the flat object the Settings tab renders.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeSettingsJson<'caller>(
    mut unowned: EnvUnowned<'caller>,
    _class: JClass<'caller>,
) -> jni::sys::jstring {
    unowned
        .with_env(|env| -> jni::errors::Result<jni::sys::jstring> {
            let body = match core() {
                Some(core) => settings_json(core),
                None => "{}".to_string(),
            };
            Ok(to_java(env, &body))
        })
        .resolve_with::<jni::errors::LogContextErrorAndDefault, _>(|| "native call failed".to_string())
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
pub extern "system" fn Java_app_clotch_NativeBridge_nativeSetSetting<'caller>(
    mut unowned: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    path: JString<'caller>,
    value: JString<'caller>,
) -> jni::sys::jstring {
    unowned
        .with_env(|env| -> jni::errors::Result<jni::sys::jstring> {
            let path = from_java(env, &path);
            let value = from_java(env, &value);
            let body = match core() {
                None => json!({ "error": "engine not started" }).to_string(),
                Some(core) => match apply_setting(core, &path, &value) {
                    Ok(()) => json!({ "ok": true }).to_string(),
                    Err(e) => json!({ "error": e }).to_string(),
                },
            };
            Ok(to_java(env, &body))
        })
        .resolve_with::<jni::errors::LogContextErrorAndDefault, _>(|| "native call failed".to_string())
}

/// A narrow, explicit set of settings rather than a free-form path.
///
/// `apply_setting_by_path` exists for scripts and accepts several aliases per
/// setting; passing raw UI values through it would make the phone's controls
/// only as correct as its spellings. Each arm here reads like the row it came
/// from, and unknown names fail loudly.
fn apply_setting(core: &Core, path: &str, value: &str) -> Result<(), String> {
    let save = |mutate: &dyn Fn(&mut RecorderConfig)| {
        core.bridge
            .update_and_save_config(|c| mutate(c))
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    match path {
        "quality" => save(&|c| {
            if let Some(q) = crate::recorder::Quality::parse_str(value) {
                c.quality = q;
            }
        }),
        "fps" => save(&|c| c.fps = crate::recorder::Fps::from_u32(value.parse().unwrap_or(60))),
        "audio" => save(&|c| c.audio = audio_mode(value)),
        "bufferMins" => save(&|c| {
            let mins: u64 = value.parse().unwrap_or(2).clamp(1, 30);
            c.buffer_duration_secs = mins * 60;
        }),
        "micMuted" => save(&|c| c.mic_muted = parse_bool(value)),
        "separateAudio" => save(&|c| c.separate_audio_tracks = parse_bool(value)),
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
        "publishFolder" => save(&|c| {
            c.storage.publish_folder = value.trim().trim_matches('/').to_string()
        }),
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
pub extern "system" fn Java_app_clotch_NativeBridge_nativeSaveReplay<'caller>(
    _unowned: EnvUnowned<'caller>,
    _class: JClass<'caller>,
) {
    if let Some(core) = core() {
        core.bridge.trigger_save_replay();
    }
}

/// Toggles mic mute, returning the new state so the switch can settle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeToggleMic<'caller>(
    _unowned: EnvUnowned<'caller>,
    _class: JClass<'caller>,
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
pub extern "system" fn Java_app_clotch_NativeBridge_nativeDeleteClip<'caller>(
    mut unowned: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    path: JString<'caller>,
    thumb: JString<'caller>,
) -> jni::sys::jstring {
    unowned
        .with_env(|env| -> jni::errors::Result<jni::sys::jstring> {
            let path = from_java(env, &path);
            let thumb = from_java(env, &thumb);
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
            Ok(to_java(env, &body))
        })
        .resolve_with::<jni::errors::LogContextErrorAndDefault, _>(|| "native call failed".to_string())
}

/// Lets Java hand the Activity over once it exists, for the calls that need
/// one (starting the projection dialog, playing a clip).
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeAttachActivity<'caller>(
    _unowned: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    activity: JObject<'caller>,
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

// ------------------------------------------------------------------- discord

/// One line of presence, plus whether it is live.
///
/// The UI cannot ask Discord directly: the client speaks over a local socket
/// that only the desktop build can reach, and the Android app runs the same
/// presence client over `ipc-local`. So the app reports what it *would* show and
/// whether a handshake has succeeded, and the Settings row renders both.
fn presence_json() -> serde_json::Value {
    use crate::integrations::discord;

    let enabled = discord::is_discord_rpc_enabled();
    let connected = discord::is_discord_rpc_active();
    let game = core()
        .and_then(|c| c.bridge.query_live_game_state())
        .map(|s| s.active_game)
        .filter(|g| !g.trim().is_empty());

    json!({
        "enabled": enabled,
        "connected": connected,
        "game": game,
        // The share text is what "Share status" puts on the clipboard when the
        // handshake never happens, so it has to be readable on its own.
        "line": match &game {
            Some(g) if enabled => format!("Playing {g}"),
            Some(g) => format!("Playing {g} (presence off)"),
            None if enabled => "Clotch is running, waiting for a game".to_string(),
            None => "Presence is off".to_string(),
        },
    })
}

/// Presence state for the Settings card and the in-app status row.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeDiscordStatus<'caller>(
    mut unowned: EnvUnowned<'caller>,
    _class: JClass<'caller>,
) -> jni::sys::jstring {
    unowned
        .with_env(|env| -> jni::errors::Result<jni::sys::jstring> {
            Ok(to_java(env, &presence_json().to_string()))
        })
        .resolve_with::<jni::errors::LogContextErrorAndDefault, _>(|| "native call failed".to_string())
}

/// Re-tries the presence handshake now, so a user can recover without a restart.
///
/// Returns the same shape as `nativeDiscordStatus`. The retry is deliberately
/// cheap: it only flips the connection attempt, it does not restart the app or
/// the recorder.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_clotch_NativeBridge_nativeDiscordReconnect<'caller>(
    mut unowned: EnvUnowned<'caller>,
    _class: JClass<'caller>,
) -> jni::sys::jstring {
    unowned
        .with_env(|env| -> jni::errors::Result<jni::sys::jstring> {
            // The presence worker owns its socket, so the only supported retry
            // is to re-assert the enabled flag it re-reads on its next loop.
            crate::integrations::discord::set_discord_rpc_enabled(true);
            Ok(to_java(env, &presence_json().to_string()))
        })
        .resolve_with::<jni::errors::LogContextErrorAndDefault, _>(|| "native call failed".to_string())
}
