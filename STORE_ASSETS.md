# Store screenshot and video plan

No app code written yet. This covers the assets Google Play and Flathub/AppImage
listings need.

## What is ready

`artifacts/icons/` — extracted from `clotch.ico` and resized:

| File | Use |
|---|---|
| `play-store-512.png` | Play Console app icon (512×512, required) |
| `ic_launcher-{mdpi..xxxhdpi}.png` | Android legacy launcher icons |
| `clotch-{16..512}.png` | Linux hicolor icon theme |

Caveat: the source `.ico` had no entry above 256×256, and the artwork is
237×235 inside that. Everything above 256 is Lanczos upscaling. Usable, but a
true 512 export or SVG of the original mark would be sharper. Also still
missing for Play: the 432×432 adaptive icon foreground/background layers, and
Flathub's 128/256 requirements are already covered.

## The screenshot problem

A screenshot has to be the app actually running. Rendered mockups are a Play
policy risk ("misleading"), and reviewers do compare. So the honest path is to
run the Linux build at each aspect ratio.

Two hard limits in this workspace:

1. **No `/dev/kvm`, 2 vCPUs.** An Android emulator runs ARM translation in
   software. Booting Android 8+ and using the app is impractical here.
2. **Android UI mismatch.** Even on a real emulator, an Android screenshot
   would show the desktop-shaped egui window unless the responsive work is
   done first.

That leaves three routes:

| Route | Gets you | Cost |
|---|---|---|
| **A. Linux build under Xvfb at each resolution** | Real phones/large-tablet/foldable *aspect ratios*, real app UI | Cannot show real Android chrome, per-device insets or fold posture |
| **B. Physical Android device** | True Play-quality shots | You own it; needs one cable session + the APK |
| **C. Play Console's own device preview** | Correct framing per device class | Only generates framed previews of *your* uploads, not substitutes |

Recommendation: **A for layout validation, B for the actual store listing.**
Xvfb with Mesa `swrast`/`llvmpipe` is present, so the real app can be captured
headlessly at exact pixel sizes — useful for proving 4:3, 16:9, 21:9 and the
responsive breakpoints without a GPU. But shipping those as *Android*
screenshots would be dishonest, because they are not Android.

## Required capture sizes

Play wants 2–8 shots per type, 16:9 or 9:16, min 320px, max 3840px.

| Slot | Pixels | Aspect |
|---|---|---|
| Phone | 1080×1920 | 9:16 |
| 7" tablet | 1200×1920 | 10:16 |
| 10" tablet | 1600×2560 | 10:16 |
| Foldable (open) | 1768×2208 | 4:5 |
| Fold closed / flip cover | 1080×1920 | 9:16 |
| Feature graphic | 1024×500 | ~2:1 (required) |

Foldables use the 10" tablet slot on Play; there is no separate foldable
screenshot type. So "foldable screenshots" means tablet-slot shots that show
the app on a foldable-width canvas.

## Video

Play does not require a video. It is required in practice for
**sensitive permissions** — screen capture (MediaProjection) and, here, an
Accessibility Service. Reviewers want to see *why* it is asked for and *what*
it does. Two separate short videos, not one:

1. **Screen capture** — ~30s: recording starts, overlay appears, a clip saves.
2. **Accessibility Service** — ~45s: toggle off shows name + runtime only;
   toggle on shows K/A/D. Proves the degrade path, which is exactly the
   reviewer's worry.

Subtitles over voiceover, for three reasons: no recording gear needed, they
survive muted autoplay, and they are reviewable as text. Burned-in captions
plus a `.srt` upload.

## On generated screenshots and video

Photo/video generators cannot produce screenshots of an app that does not exist
yet, and using generated "UI" in a store listing is a rejection risk. They can
produce the *supporting* material: background art for the feature graphic,
title cards, end cards.

There is no image-generation tool in this workspace. Video generation is
available as a paid service, not a local tool. If you want generated
supporting assets, that needs a decision on the service before anything is
produced.

## Practical sequence

1. Build the Linux binary. Run under Xvfb at the six sizes above, capture with
   `import`/`ffmpeg x11grab`. This validates layout and produces honest Linux
   listing art (Flathub/AppImage page).
2. Install the APK on your phone. Take the phone shots there.
3. Foldable and tablet shots: use Play Console's device preview on uploads, or
   a device farm. Do not fake them.
4. Permission videos: record on the phone, caption with `ffmpeg` from an
   `.srt`. Script is a separate deliverable.
