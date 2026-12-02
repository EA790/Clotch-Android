# Clotch for Android

A screen recorder for Android, written in Rust. Clotch keeps a rolling buffer of
the last few minutes of screen and turns it into a clip when something worth
keeping happens, so a highlight can be saved after the fact.

This is the Android and Linux source tree. Windows support is a separate
repository.

## What works today

| Area | State |
| --- | --- |
| UI on phones, tablets, foldables | Works; bottom tab bar on phones, side rail on wider screens |
| Screen capture | MediaProjection into a MediaCodec H.264 surface (capture and encode in one GPU step) |
| Clip storage and library | Works |
| Clip editor | Works, including trimming and audio stems |
| Audio capture | Not yet — the recorder writes video-only clips |
| Linux capture backends | Not yet |
| Accessibility-based game detection | Not yet |

## Building the APK

You do not need Android Studio or Gradle. The app is one Rust shared library
plus two small Java classes, so the build uses the SDK command line tools
directly.

On your own machine:

```sh
# Rust target plus the Android SDK (build-tools, platform 34, NDK 27)
rustup target add aarch64-linux-android

./scripts/build-apk.sh --abi arm64-v8a --release
```

The result is `dist/clotch-arm64-v8a-release.apk`, signed so it installs
directly. `scripts/build-apk.sh` finds the SDK through `ANDROID_HOME`,
`ANDROID_SDK_ROOT` or `~/android-sdk`, picks the newest installed build-tools,
platform and NDK, and generates the compiler shims the Rust toolchain expects.

Downloading it from GitHub instead:

1. Open the **Actions** tab and pick the newest **Build Android APK** run.
2. Download `clotch-arm64-v8a` from the run's artifacts.
3. Unzip it and install the APK on the phone.

The workflow signs with a throwaway key, so a new build replaces the previous
one only if that install is uninstalled first. Add your own keystore (see the
comment at the end of `.github/workflows/android.yml`) once you want to keep
installing updates over the top.

## Why there is no Gradle

Gradle would pull in the Android plugin ecosystem for an app whose Java side is
two classes: a `NativeActivity` subclass and the MediaProjection consent shim.
`aapt2`, `d8`, `apksigner` and `jar` do the same job in one script.

## Permissions

- `RECORD_AUDIO`, `FOREGROUND_SERVICE_MEDIA_PROJECTION` — recording, once audio
  capture lands.
- `INTERNET` — optional stats and achievements.
- Media projection access is requested at recording time and can be revoked at
  any time from the system notification.
