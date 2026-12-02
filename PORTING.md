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

## Blocked on user decisions

- Linux capture backend priority: PipeWire vs X11.
- Whether Windows must keep shipping from the same tree (recommended: yes).
