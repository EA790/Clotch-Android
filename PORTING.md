# Porting plan — Clotch to Linux + Android

Status: analysis complete, no code written yet.

## Audit of what exists

- 108,693 lines of Rust across 105 files. 307 test functions.
- GUI: `eframe`/`egui` 0.29, 13,581 lines (`src/gui/`).
- Windows coupling: 175 `cfg(windows)` gates, 29 files import the `windows` crate.
- Module weight: `recorder/` 30,922 · `games/` 17,454 · `editor/` 15,358 ·
  `gui/` 13,581 · `stats/` 6,800 · `audio/` 6,792 · `clips/` 3,939 ·
  `tracker/` 3,064 · `integrations/` 2,725 · `core/` 2,638.
- No `.github/` directory exists. There is no `build.yml` to modify.

### The code already has non-Windows stubs

Linux builds today, but does nothing useful:

- `src/audio/engine/mod.rs` returns `Err("audio capture not supported on
  non-windows platform")` for mic and system capture.
- `src/recorder/engine/worker.rs` `spawn_capture_workers` emits
  `recorder.platform_unsupported` with reason
  `"Linux video capture backend is not implemented in this build"`.
- `src/recorder/engine/linux_support.rs` (36 lines) only *detects* whether the
  session is Wayland/X11/headless and picks PipeWire/X11Shm/KMS/Unavailable.
  It is a decision table, not a capture implementation.

So the Linux port is not "swap a library"; it is writing three backends.

### Discord is already cross-platform

`src/integrations/discord.rs` has a hand-written IPC client with both a Windows
named-pipe path and a `#[cfg(unix)]` Unix-socket path (searches
`XDG_RUNTIME_DIR`, `snap.discord`, `vesktop-ipc-`, `/tmp`). Linux rich presence
should work today. The `discord-rich-presence` crate is **named-pipe only**, so
adopting it would be a regression.

## Hard constraints (cannot be engineered away)

1. **Discord Rich Presence does not exist on mobile.** Discord's official SDK
   targets desktop/games; the mobile app has no third-party rich presence.
   Android builds show the status card in-app, never on Discord.
2. **Android cannot read other apps' internals.** No access to PUBG Mobile /
   Free Fire / CODM process memory, log files or sandboxed save data. The
   Windows build gets game state from GSI config files, log tailing, localhost
   APIs (League/Valorant lockfile) and HUD pixel sampling. Every one of those
   mechanisms is unavailable to an APK. Requested mobile-game stats require a
   different source (official API, Accessibility Service scraping, or
   user-entered data). This is the single biggest open decision.
3. **A 100%-Rust APK still needs a Java activity shell.** `android-activity`
   needs a `GameActivity`/`NativeActivity` wrapper. It is generated, not
   hand-written, so there is no Kotlin source in the repo — but the claim "no
   Java anywhere in the APK" would be false.
4. **Media Foundation does not exist off Windows.** `editor/timeline/
   mf_source_reader.rs` (1,883 lines) is the only decoder for preview frames.
   Linux and Android need a new decode path.
5. **`openh264`** needs a prebuilt native binary per target; `fdk-aac-rs` needs
   a C toolchain. Both must be vendored or replaced for Android ABIs.

## Plan

### Phase 0 — split the platform layer

Move every `windows`-crate call behind a `platform/` module with trait
boundaries: `Capture`, `AudioCapture`, `VideoDecode`, `ProcessQuery`,
`AppDataDir`, `OpenExternal`. Keep Windows behaviour byte-identical. Deliverable:
`cargo check --target x86_64-unknown-linux-gnu` with zero `windows`-crate errors
and the existing 307 tests still passing on Windows.

### Phase 1 — Linux capture and audio

Pick a display backend first (PipeWire portal is the modern path, X11 XShm
covers older sessions), then audio via `cpal` (mic) and PipeWire (system
loopback), then encode. Decode for the editor via `ffmpeg-next` or pure-Rust
`openh264`. This is the largest single chunk of new code.

### Phase 2 — Android target

`eframe` runs on Android through `android-activity` with a glow/GLES renderer.
Add `Target::android` in Cargo, `cargo-ndk`, four ABIs, and replace capture with
`MediaProjection` (user consent per session) plus `cpal`/`oboe` audio.
Drop-in replacements needed for `trash` (1 call site) and `sysinfo`.

### Phase 3 — data layer

New self-contained module, network + filesystem only, no platform coupling:

- Desktop: Steam (`libraryfolders.vdf` + `appmanifest_*.acf` + optional Web API
  for playtime), GOG (`galaxy-2.0.db` SQLite), running process from
  `/proc/<pid>/cmdline` matched against a local JSON mapping.
- Cross-platform: RetroAchievements REST API with username + web key.
- Local JSON mapping file for the requested title list, so it is data not code.

### Phase 4 — CI

New `.github/workflows/build.yml` (does not exist today): Linux matrix for
AppImage/deb/rpm/pacman, Android APK + AAB with signing from repo secrets,
Windows job kept to prevent regression.

### Phase 5 — responsive UI

`src/gui/theme.rs` is a clean palette struct, so colours transfer exactly. Work
is layout only: collapse the fixed 176px sidebar to a drawer/bottom bar below
~700px, make the editor timeline scroll instead of shrink, respect foldable
width brackets and insets.

## Data-source feasibility (probed, not assumed)

Live probes run from this workspace, 2026-12-02:

| Endpoint | Result |
|---|---|
| `store.steampowered.com/api/appdetails?appids=730` | 200, returns `header_image`, `capsule_image` |
| `shared.akamai.steamstatic.com/.../header.jpg` | 200, direct CDN, no key |
| `api.gog.com/products/<id>` | 200, title + images |
| `api.mojang.com/users/profiles/minecraft/<name>` | 200, uuid + name |
| `retroachievements.org/API/API_GetUserProfile.php` | 401 without key (API exists) |
| Steam Web API `IPlayerService/GetOwnedGames` | 401 without key (API exists) |
| `api.pubg.com` | 404 on every path — no public endpoint |

Crates confirmed on crates.io: `ocrs` 0.14 (`rten` feature, pure-Rust OCR),
`cpal` 0.18, `pipewire` 0.10, `oboe` 0.6, `android-activity` 0.6,
`ffmpeg-next` 9.1. Note repo pins `eframe` 0.29 while 0.38 is current.

### Per-title status

- **Verified source (files/API):** Steam, GOG, Minecraft, RetroAchievements.
- **Likely from local files, needs a format spike:** Unciv (JSON saves),
  Dead Cells (JSON save), Terraria, House Flipper, Theotown, PPSSPP, Dolphin,
  Eden, Vita3K (each emulator has its own config; playtime is not standardised).
- **No source:** PUBG Mobile, PUBG Lite, PUBG Flash, Free Fire, CODM,
  Blood Strike Max, Arena Breakout (Android), Football Legacy, Bootroom,
  Club Legend, Footlord, Dream League Soccer, MJ Launcher, Armsx2 Nightly.
  These fall back to Accessibility Service.

### Fallback behaviour (user-specified)

If the Accessibility Service toggle is off, show only the app name and how long
it has been in the foreground. Degrade, never error.

## Decided scope (user, 2026-12-02)

Windows support is **removed from this tree** — Windows is built from separate
source. All backends auto-detect at runtime; no user-facing selection.

### Linux capture chain (probe in this order)

| Order | Backend | Detects by | Covers |
|---|---|---|---|
| 1 | PipeWire portal | `pipewire` socket + `XDG_SESSION_TYPE=wayland` | Wayland, Hyprland, GNOME, KDE |
| 2 | X11 XShm | `DISPLAY` set, X server reachable | X11, and VNC sessions (Xvfb/TigerVNC expose an X display) |
| 3 | VNC / RFB | `Xvfb`/`wayvnc`/`xvnc` in session, or `VNCDESKTOP` env | headless remote desktops |
| 4 | none | fall through | emit `recorder.platform_unsupported`, stay usable |

"Hyprland" (note spelling — it is Hyprland, not Hyperland) needs no separate
backend: `xdg-desktop-portal-hyprland` exposes the same PipeWire screencast, and
`wlr-screencopy` is the fallback. VNC is a *framebuffer transport*, not a local
capture API — the useful reading is "capture the virtual X display when running
inside a VNC session", which the X11 stage already handles. Acting as a VNC
*server* is a separate feature, out of scope unless asked.

### Linux audio chain

| Order | Backend | Crate |
|---|---|---|
| 1 | PipeWire | `pipewire` 0.10 |
| 2 | PulseAudio | `libpulse-binding` 2.30 |
| 3 | ALSA | `cpal` 0.18 (also handles mic on all three) |

System loopback: PipeWire and Pulse both expose monitor sources; ALSA alone does
not, so on bare ALSA only the mic is available.

### Renderers — OpenGL 2.4 (Linux) / GLES 2.3 (Android)

Correction to an earlier note: egui's GL backend **does** go below GL 3.
`egui_glow/src/shader_version.rs` emits exactly four profiles —
`#version 120`, `#version 140`, `#version 100` (ES), `#version 300 es` — and
`vao.rs` emulates vertex arrays when the context lacks them
(`ARB_vertex_array_object` on GL 2, `OES_vertex_array_object` on GLES 2).
So the real support matrix is:

| Requested | Support | Notes |
|---|---|---|
| OpenGL 2.0 / 2.1 | **Yes** | `#version 120` path, emulated VAOs. Technically works. |
| OpenGL 3.0 / 3.1 | **Yes** | `#version 140`; deprecated/removed symbols handled by glow. |
| OpenGL 3.2+ core | **Yes** | Most common target, VAOs native. |
| OpenGL 4.0 – 4.6 | **Yes** | Shader stays `#version 140`; a 4.x context just runs it. No 4.x-specific features used, which is what makes it safe. |
| GLES 2.0 | **Yes** | `#version 100`, `OES_vertex_array_object` emulation. |
| GLES 3.0 / 3.1 / 3.2 | **Yes** | `#version 300 es`. |

Practical reading: everything you asked for is supported. The labelled tiers
collapse into **two shader paths** (`120`/`140` desktop, `100`/`300 es` mobile),
chosen at runtime from `GL_SHADING_LANGUAGE_VERSION`. We do not need to write
per-version renderer code, and we should not — pinning a GL 2.1 context on a
machine that supports 4.6 would lose performance for nothing.

Recommended request order (glutin, auto, no UI):
1. GL 3.3 core (what nearly every driver gives happily)
2. GL 2.1 compatibility (old Intel/Mesa, VMs, some remote desktops)
3. GLES 3.0, then GLES 2.0 native (embedded, RK3399-class boards)

On Android, eframe already ships `android-game-activity` / `android-native-activity`
and requests GLES via glutin with a GLES fallback, matching the "use the OS
default" requirement.

One caveat worth stating: GL 2.1 contexts are **compatibility-profile** and the
position attribute relies on the driver's default `0` binding
(`V(x) = vec3(x)` in the shared shader). It works, but 2.1 is the least-tested
path upstream — worth pinning a smoke test rather than trusting it silently.

### glibc 2 and glibc 3 (Linux)

`gl 2` / `gl 3` here means **glibc** versions, not OpenGL. Confirmed state:

- Latest glibc is **2.44**. **glibc 3 does not exist yet** — nothing to build
  against, only forward compatibility to preserve.
- The trap: a binary built on glibc 2.44 requires 2.44 symbol versions and will
  refuse to start on older distros (`GLIBC_2.3x not found`). Building *newer*
  never helps; the fix is building *older*.
- Strategy: pin the CI container to the oldest glibc still worth supporting
  (Ubuntu 22.04 = glibc 2.35 is the pragmatic floor for deb/rpm/AppImage on
  current Debian/Fedora/Arch). One container, one binary, produced once and
  packaged four ways. Never build packages on the host distro.
- glibc 3 readiness: no static linking against glibc internals, no versioned
  symbol tricks, keep the FFI surface to stable APIs (X11, libpulse, PipeWire).
  A glibc 3 bump would then be a rebuild, not a port.
- Alternative considered: **musl static**. Rejected as the default because GPU
  drivers and Vulkan ICDs are `dlopen`ed at runtime and musl static builds break
  that path; it would also fight PipeWire/Pulse. Keep musl as a future option
  for a headless CLI, not the GUI.

Plan: try wgpu (Vulkan→GLES→GL3) first, fall back to glow (GLES3→GLES2), pick
whichever initialises. One renderer choice, auto-fallback, no settings UI.

### Linux system dependencies

glow on Linux needs, per `egui_glow` docs, at minimum:
`libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev`.
Plus whatever the capture/audio chain selects: PipeWire, Pulse, X11, Vulkan
loader, EGL.

### Packaging and CI

`build.yml` — one workflow, tag-triggered plus `workflow_dispatch`.

**Linux, two architectures × four package formats:**

| Artifact | Tool | amd64 | arm64 |
|---|---|---|---|
| `.deb` | `cargo-deb` 3.8 | yes | yes |
| `.rpm` | `cargo-generate-rpm` 0.21 | yes | yes |
| `.pkg.tar.zst` | `makepkg` + PKGBUILD | yes | yes |
| `.AppImage` | `cargo-appimage` 2.4 | yes | yes |

Runner: `ubuntu-22.04` and `ubuntu-22.04-arm` — both exist as hosted labels, so
arm64 is native, not QEMU. Each arch builds **one** binary and packages it four
ways, so the AppImage and the deb contain byte-identical code. Container pinned
to Ubuntu 22.04 for both (glibc 2.35 floor).

**Android:**

- `cargo-ndk` 4.1, ABIs: `arm64-v8a`, `armeabi-v7a`, `x86`, `x86_64`.
- `minSdkVersion 26` (Android 8.0), as requested; `android-activity` 0.6 needs
  Rust 1.85 and supports well below API 26, so no conflict.
- `targetSdkVersion` at the current Play requirement.
- `bundleRelease` → **AAB** for Play; `assembleRelease` → **APK** for sideload.
  Both from one build. Note: an AAB cannot be installed directly — that is why
  both are produced.
- Signing: `KEYSTORE_BASE64`, `KEY_ALIAS`, `KEY_PASSWORD`, `STORE_PASSWORD` from
  repo secrets. Never in the workflow file.

**macOS:** not built. Out of scope by request.

### Form factors and aspect ratios

Android: phones, tablets, foldables. Linux: 4:3, 16:9, 21:9 plus real
fullscreen.

- `clips_page.rs` already has a responsive grid (`avail_w >= 1120` → more
  columns, `>= 480` → fewer). That pattern extends to the rest.
- Sidebar `exact_width(176.0)` becomes a drawer/bottom bar under ~700px;
  editor timeline scrolls instead of shrinking.
- Min window `520×480` stays as the desktop floor; Android gets its own
  safe-area insets.
- 21:9 ultrawide and 4:3 both need the stats/timeline columns to flex, not
  stretch — cap content width and centre.
- **Foldable caveat:** true hinge/posture detection comes from
  `androidx.window`, which is Java. With no Kotlin in the project we get resize
  events and width breakpoints, but not the fold angle. Continuous-width
  layout handles the common cases; exact hinge-awareness would require a
  Java dependency, which conflicts with the 100%-Rust constraint.

### Foldables — build split vs single build

Requested: a separate `ClotchFF<ver>.apk` carrying the hinge code, tablets
staying in the normal build.

Merging two toolchain claims in one CI job means one of three things:

| Option | How | Cost |
|---|---|---|
| **A. One APK, JNI only** | `android-activity` gives a `JNIEnv`; call `androidx.window` through JNI in pure Rust | No Java/Kotlin source at all. JNI glue is ~150 lines and fully ours. |
| **B. Split build, tiny Kotlin** | `ClotchFF` variant includes a small Kotlin class querying `WindowInfoTracker`, normal build excludes it | Two APKs, a product flavour, and the only Kotlin in the tree. |
| **C. Split build, same JNI code** | Both APKs share identical Rust; the FF APK just enables hinge features | Pointless — identical binaries if the code is JNI. |

**C makes the split redundant**, which is the important finding: a separate
artifact only earns its keep if the FF build contains something the normal one
cannot. With JNI, that something is just a runtime capability check.

Also worth stating plainly: `androidx.window` **is AndroidX**, and AndroidX
ships Kotlin bytecode. "5% Kotlin" written by us is unavoidable; the dependency
being Kotlin is not something a Gradle flag avoids. If the requirement is
"our source is 100% Rust", option A satisfies it. If it is "no Kotlin bytecode
in the APK at all", then hinge detection has to be replaced with plain
`Configuration` width buckets, which lose the fold angle.

Recommendation: **option A, one APK.** Detect hinge at runtime via JNI, ship a
single artifact for phones, tablets and foldables. If you still want the
separate file for distribution reasons, option B costs one product flavour and
one small Kotlin class, and I will build it that way instead.

### Windows removal inventory

Delete outright (12,737 lines):

- `src/audio/engine/win/` — 6 files, 4,186 lines (WASAPI, loopback, sessions)
- `src/recorder/engine/capture/dxgi.rs` — 1,746
- `src/recorder/engine/capture/h264_encoder.rs` — 2,686
- `src/recorder/engine/capture/h264_decoder.rs` — 1,532
- `src/recorder/engine/capture/window_context.rs` — 602
- `src/recorder/engine/mf_runtime.rs` — 102
- `src/recorder/engine/priority.rs` — 350
- `src/editor/timeline/mf_source_reader.rs` — 1,883

Then strip ~104 `cfg(windows)` blocks from shared files
(`video_preview.rs`, `audio_preview.rs`, `tracker/event_bus.rs`,
`recorder/engine/worker.rs`, `core/shell.rs`, `editor/export.rs`, `main.rs`),
drop the `windows` crate and `winres` from `Cargo.toml`, and drop the `.ico` /
`build.rs` resource block.

**Good news on decode:** `openh264` is already used unconditionally in
`editor/clip.rs`, `editor/export.rs`, `timeline/asset_workers.rs` and
`video_preview.rs`. Media Foundation was only a Windows fast path. Deleting it
leaves a working pure-Rust decode path — no replacement dependency needed.
Encode is the real gap: MF/NVENC goes away, so encoding moves to `openh264`'s
encoder or ffmpeg.

## Remaining decision

- Nothing blocking. Windows removal is the only destructive step and needs a
  go-ahead before the first commit.
