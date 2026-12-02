# Clotch Live Probe (`clotch_live_probe.md`)

- **Status:** `SHUTDOWN_CLEAN` | **PID:** `21272` | **Profile:** `release` | **Cores:** `6` | **Uptime:** `00:00:35`
- **Started:** `12:04:03.304` | **Updated:** `12:04:38.819` | **File:** `C:\Users\eyuri\Documents\Heavi\clotch_live_probe.md`
- **Live Context:** Game=`-` | Phase=`IDLE` | UI=`Clips` (`recording_active`, playing=`false`) | Recorder=`Recording` (`Desktop`, backend=`NvencD3d11`, `1920x1080@120`, path=`ZERO_COPY_DXGI_SURFACE`)
- **Args:** `C:\Users\eyuri\Documents\Heavi\target\release\heavi.exe`

## Active Health Verdict (Detected Issues)
- `[RAM GROWTH]` WorkingSet `+8.5 MB` (`19.3 MB`), Private `+250.2 MB` (`252.7 MB`) vs startup
- `[UNACCOUNTED RAM]` `249.4 MB` outside tracked caches (D3D11/DXGI/MFT/egui/allocator)

## 1. Real-Time Process CPU, RAM & Handles
| Metric | Current | Delta vs Start | Session Peak |
|---|---:|---:|---:|
| System CPU | `10.7%` | `—` | `18.1%` |
| 1-Core Equiv CPU | `64.2%` | `—` | `108.7%` |
| Working Set RAM | `19.3 MB` | `+8.5 MB` | `166.8 MB` |
| Private Commit RAM | `252.7 MB` | `+250.2 MB` | `350.0 MB` |
| Active Threads | `51` | `+51` | `70` |
| Handles / GDI / USER | `953` / `28` / `38` | `+787` handles | `1108` peak handles |

## 2. Memory & Pipeline Breakdown
| Subsystem | Current | Share of Private | Details |
|---|---:|---:|---|
| RingBuffer | `0.0 MB` | `0.0%` | dropped=`0`, enc_p99=`1.38ms`, telem_drops=`0` |
| DecodedFrameCache | `0.0 MB` | `0.0%` | editor decoded frames |
| ThumbnailCache (Mem) | `3.3 MB` | `1.3%` | disk=`2.5 MB` |
| AudioStems | `0.0 MB` | `0.0%` | audio capture ring |
| Unaccounted / Runtime & GPU | `249.4 MB` | `98.7%` | D3D11/DXGI/MFT/egui/allocator heap |

## 3. CPU Hotspots by Thread (Top 12)
| TID | Thread Name | Recent CPU (1-Core) | Peak CPU (1-Core) | Total CPU Time | State |
|---:|---|---:|---:|---:|---|
| `21732` | `main` | `32.1%` | `61.0%` | `10281 ms` | `HOT` |
| `19840` | `#19840` | `17.5%` | `37.7%` | `5406 ms` | `HOT` |
| `25036` | `clotch-dev-probe` | `5.8%` | `5.9%` | `1468 ms` | `active` |
| `20496` | `clotch-video-dxgi` | `4.4%` | `9.5%` | `890 ms` | `active` |
| `25232` | `clotch-audio-aac` | `0.0%` | `3.0%` | `125 ms` | `idle` |
| `20996` | `#20996` | `0.0%` | `0.0%` | `15 ms` | `idle` |
| `296` | `tokio-rt` | `0.0%` | `1.5%` | `15 ms` | `idle` |
| `24732` | `tokio-rt` | `0.0%` | `1.2%` | `15 ms` | `idle` |
| `13568` | `clotch-thumb-pool-0` | `0.0%` | `0.0%` | `0 ms` | `idle` |
| `24756` | `clotch-discord-rpc` | `0.0%` | `0.0%` | `0 ms` | `idle` |
| `17984` | `#17984` | `0.0%` | `0.0%` | `0 ms` | `idle` |
| `24244` | `#24244` | `0.0%` | `0.0%` | `0 ms` | `idle` |

## 4. Resource Spikes & Action Attribution (Latest 25)
| Time | Trigger / Attributed Cause | CPU (Before->After) | RAM (Before->After) | Hot Thread | Location |
|---|---|---|---|---|---|
| `12:04:31.730` | ui.editor_playback: playing (+1054ms after action) | `14.7% -> 16.7% (+1.9%)` | `13.3 -> 82.6 MB (+69.3 MB)` | `main (47.1%)` | `src/gui/mod.rs:2707` |
| `12:04:30.674` | ui.editor_playback: paused (+959ms after action) | `13.6% -> 14.7% (+1.1%)` | `16.4 -> 33.1 MB (+16.7 MB)` | `main (50.9%)` | `src/gui/mod.rs:2707` |
| `12:04:29.165` | ui.editor_playback: playing (+1068ms after action) | `12.5% -> 13.6% (+1.1%)` | `12.0 -> 75.9 MB (+63.9 MB)` | `main (42.3%)` | `src/gui/mod.rs:2707` |
| `12:04:28.095` | ui.editor_playback: paused (+999ms after action) | `15.8% -> 12.5% (-3.2%)` | `18.1 -> 33.8 MB (+15.7 MB)` | `main (38.7%)` | `src/gui/mod.rs:2707` |
| `12:04:22.548` | Background RAM growth (WS +15.1 MB, Priv +14.9 MB) | `13.8% -> 11.9% (-1.8%)` | `119.6 -> 134.7 MB (+15.1 MB)` | `main (31.3%)` | `runtime/background` |
| `12:04:20.451` | ui.editor_playback: playing (+1069ms after action) | `2.0% -> 12.5% (+10.5%)` | `30.0 -> 113.6 MB (+83.7 MB)` | `main (37.4%)` | `src/gui/mod.rs:2707` |
| `12:04:08.009` | Background RAM growth (WS +83.5 MB, Priv +129.6 MB) | `14.8% -> 13.9% (-1.0%)` | `75.5 -> 159.1 MB (+83.5 MB)` | `main (30.9%)` | `runtime/background` |
| `12:04:06.775` | Background RAM growth (WS +45.4 MB, Priv +86.6 MB) | `2.0% -> 14.8% (+12.9%)` | `30.1 -> 75.5 MB (+45.4 MB)` | `main (61.0%)` | `runtime/background` |
| `12:04:04.363` | Background RAM growth (WS +19.3 MB, Priv +2.4 MB) | `0.0% -> 1.0% (+1.0%)` | `10.8 -> 30.1 MB (+19.3 MB)` | `#16128 (0.0%)` | `runtime/background` |

## 5. Errors, Panics & Suppressed Events (Grouped)
### 5A. Errors, Warnings & Panics (Location & Reason)
_Zero errors/warnings recorded so far._

### 5B. Suppressed / Dropped Events (Why Events Didn't Fire)
_Zero suppressed events recorded so far._

## 6. Event Bus & Clean Folded Activity Timeline
### 6A. Accepted Events Summary (`EventBus`)
| Count | Last Time | Game | Kind | Source | Conf | Last Seq | Location | Last Payload |
|---:|---|---|---|---|---|---:|---|---|
| `×7` | `12:04:33.817` | `system` | `recorder.status` | `engine` | `confirmed` | `13` | `src/recorder/engine/mod.rs:1109` | target=Desktop recording=true |
| `×6` | `12:04:33.816` | `system` | `ui.clip_viewer_state` | `gui` | `confirmed` | `12` | `src/bridge.rs:334` | active=false |
| `×1` | `12:04:06.951` | `system` | `audio.mic_ready` | `engine` | `confirmed` | `1` | `src/audio/engine/mod.rs:375` | device_id={0.0.1.00000000}.{d14e7e18-0440-428... device_name=... |

### 6B. Clean Activity Timeline (Newest First — Consecutive Duplicates Folded)
| Time | Tag | Repeat | CPU% (Δ) | RAM MB (Δ) | Details | Hot Thread | Location |
|---|---|---:|---:|---:|---|---|---|
| `12:04:38.819` | `SYS` | `1` | `10.7% (+0.0)` | `19.3 (+0.0)` | Clean application shutdown | `main (32.1%)` | `src/main.rs` |
| `12:04:38.816` | `ENGINE` | `1` | `10.7% (+8.0)` | `19.3 (-16.9)` | [MF_LIFECYCLE] MFShutdown completed for process | `main (32.1%)` | `src/recorder/engine/mf_runtime.rs:96` |
| `12:04:36.611` | `UI` | `×2` | `2.7% (+0.0)` | `36.2 (+19.0)` | ui.key: Escape tab=Clips | `main (8.9%)` | `src/gui/mod.rs:2746` |
| `12:04:33.823` | `UI` | `1` | `8.0% (+0.0)` | `17.2 (+7.2)` | ui.editor_playback: paused | `main (25.4%)` | `src/gui/mod.rs:2707` |
| `12:04:33.817` | `EVENT` | `1` | `8.0% (+0.0)` | `10.0 (+2.2)` | #13 system :: recorder.status (engine, confirmed) \| target=Desktop recording=true | `main (25.4%)` | `src/recorder/engine/mod.rs:1109` |
| `12:04:33.816` | `EVENT` | `1` | `8.0% (+0.0)` | `7.7 (+0.4)` | #12 system :: ui.clip_viewer_state (gui, confirmed) \| active=false | `main (25.4%)` | `src/bridge.rs:334` |
| `12:04:33.816` | `UI` | `1` | `8.0% (+0.0)` | `7.3 (-79.8)` | ui.viewer_recorder_pause: resumed | `main (25.4%)` | `src/gui/mod.rs:2595` |
| `12:04:33.806` | `UI` | `1` | `8.0% (+0.0)` | `87.1 (+0.0)` | ui.close_editor: clip_id=4658585473285579576 | `main (25.4%)` | `src/gui/mod.rs:1327` |
| `12:04:33.806` | `UI` | `1` | `8.0% (-8.7)` | `87.1 (+4.5)` | ui.click: LClick at (65,31) tab=Editor | `main (25.4%)` | `src/gui/mod.rs:2740` |
| `12:04:31.730` | `SPIKE` | `1` | `16.7% (+1.9)` | `82.6 (+69.3)` | ui.editor_playback: playing (+1054ms after action) | `main (47.1%)` | `src/gui/mod.rs:2707` |
| `12:04:30.625` | `UI` | `1` | `14.7% (+0.0)` | `13.3 (+7.8)` | ui.editor_playback: playing | `main (50.9%)` | `src/gui/mod.rs:2707` |
| `12:04:30.620` | `EVENT` | `1` | `14.7% (+0.0)` | `5.5 (+2.1)` | #11 system :: recorder.status (engine, confirmed) \| target=Paused (Clip Viewer) recording=false | `main (50.9%)` | `src/recorder/engine/mod.rs:1109` |
| `12:04:30.620` | `EVENT` | `1` | `14.7% (+0.0)` | `3.4 (+0.1)` | #10 system :: ui.clip_viewer_state (gui, confirmed) \| active=true | `main (50.9%)` | `src/bridge.rs:334` |
| `12:04:30.620` | `UI` | `1` | `14.7% (+0.0)` | `3.3 (+0.8)` | ui.viewer_recorder_pause: paused_for_viewer | `main (50.9%)` | `src/gui/mod.rs:2595` |
| `12:04:30.619` | `UI` | `1` | `14.7% (+0.0)` | `2.5 (-30.4)` | ui.navigate: Clips -> Editor | `main (50.9%)` | `src/gui/mod.rs:891` |
| `12:04:30.614` | `UI` | `1` | `14.7% (+0.0)` | `33.0 (-0.2)` | ui.click: LClick at (440,599) tab=Clips | `main (50.9%)` | `src/gui/mod.rs:2740` |
| `12:04:30.674` | `SPIKE` | `1` | `14.7% (+1.1)` | `33.1 (+16.7)` | ui.editor_playback: paused (+959ms after action) | `main (50.9%)` | `src/gui/mod.rs:2707` |
| `12:04:29.714` | `UI` | `1` | `13.6% (+0.0)` | `16.4 (+7.7)` | ui.editor_playback: paused | `main (42.3%)` | `src/gui/mod.rs:2707` |
| `12:04:29.711` | `EVENT` | `1` | `13.6% (+0.0)` | `8.8 (+2.2)` | #9 system :: recorder.status (engine, confirmed) \| target=Desktop recording=true | `main (42.3%)` | `src/recorder/engine/mod.rs:1109` |
| `12:04:29.711` | `EVENT` | `1` | `13.6% (+0.0)` | `6.5 (+0.5)` | #8 system :: ui.clip_viewer_state (gui, confirmed) \| active=false | `main (42.3%)` | `src/bridge.rs:334` |
| `12:04:29.711` | `UI` | `1` | `13.6% (+0.0)` | `6.1 (-73.1)` | ui.viewer_recorder_pause: resumed | `main (42.3%)` | `src/gui/mod.rs:2595` |
| `12:04:29.702` | `UI` | `1` | `13.6% (+0.0)` | `79.2 (+0.0)` | ui.close_editor: clip_id=14972185017375609733 | `main (42.3%)` | `src/gui/mod.rs:1327` |
| `12:04:29.702` | `UI` | `1` | `13.6% (+0.0)` | `79.2 (+3.3)` | ui.click: LClick at (60,34) tab=Editor | `main (42.3%)` | `src/gui/mod.rs:2740` |
| `12:04:29.165` | `SPIKE` | `1` | `13.6% (+1.1)` | `75.9 (+63.9)` | ui.editor_playback: playing (+1068ms after action) | `main (42.3%)` | `src/gui/mod.rs:2707` |
| `12:04:28.051` | `UI` | `1` | `12.5% (+0.0)` | `12.0 (+7.7)` | ui.editor_playback: playing | `main (38.7%)` | `src/gui/mod.rs:2707` |
| `12:04:28.046` | `EVENT` | `1` | `12.5% (+0.0)` | `4.3 (+2.1)` | #7 system :: recorder.status (engine, confirmed) \| target=Paused (Clip Viewer) recording=false | `main (38.7%)` | `src/recorder/engine/mod.rs:1109` |
| `12:04:28.046` | `EVENT` | `1` | `12.5% (+0.0)` | `2.2 (+0.1)` | #6 system :: ui.clip_viewer_state (gui, confirmed) \| active=true | `main (38.7%)` | `src/bridge.rs:334` |
| `12:04:28.046` | `UI` | `1` | `12.5% (+0.0)` | `2.0 (+0.8)` | ui.viewer_recorder_pause: paused_for_viewer | `main (38.7%)` | `src/gui/mod.rs:2595` |
| `12:04:28.045` | `UI` | `1` | `12.5% (+0.0)` | `1.2 (-32.5)` | ui.navigate: Clips -> Editor | `main (38.7%)` | `src/gui/mod.rs:891` |
| `12:04:28.040` | `UI` | `1` | `12.5% (+0.0)` | `33.7 (-0.1)` | ui.click: LClick at (488,589) tab=Clips | `main (38.7%)` | `src/gui/mod.rs:2740` |
| `12:04:28.095` | `SPIKE` | `1` | `12.5% (-3.2)` | `33.8 (+15.7)` | ui.editor_playback: paused (+999ms after action) | `main (38.7%)` | `src/gui/mod.rs:2707` |
| `12:04:27.096` | `UI` | `1` | `15.8% (+0.0)` | `18.1 (+7.0)` | ui.editor_playback: paused | `main (56.2%)` | `src/gui/mod.rs:2707` |
| `12:04:27.091` | `EVENT` | `1` | `15.8% (+0.0)` | `11.1 (+1.7)` | #5 system :: recorder.status (engine, confirmed) \| target=Desktop recording=true | `main (56.2%)` | `src/recorder/engine/mod.rs:1109` |
| `12:04:27.090` | `EVENT` | `1` | `15.8% (+0.0)` | `9.4 (+0.4)` | #4 system :: ui.clip_viewer_state (gui, confirmed) \| active=false | `main (56.2%)` | `src/bridge.rs:334` |
| `12:04:27.090` | `UI` | `1` | `15.8% (+0.0)` | `9.0 (-132.2)` | ui.viewer_recorder_pause: resumed | `main (56.2%)` | `src/gui/mod.rs:2595` |
| `12:04:27.078` | `UI` | `1` | `15.8% (+0.0)` | `141.3 (+0.0)` | ui.close_editor: clip_id=11732841707020501147 | `main (56.2%)` | `src/gui/mod.rs:1327` |
| `12:04:27.078` | `UI` | `1` | `15.8% (+9.3)` | `141.3 (+0.2)` | ui.click: LClick at (51,31) tab=Editor | `main (56.2%)` | `src/gui/mod.rs:2740` |
| `12:04:25.626` | `UI` | `1` | `6.5% (-5.5)` | `141.0 (+6.3)` | ui.click: LClick at (368,613) tab=Editor | `main (19.4%)` | `src/gui/mod.rs:2740` |
| `12:04:22.548` | `SPIKE` | `1` | `11.9% (-0.5)` | `134.7 (+21.1)` | Background RAM growth (WS +15.1 MB, Priv +14.9 MB) | `main (31.3%)` | `runtime/background` |
| `12:04:20.451` | `SPIKE` | `1` | `12.5% (+10.5)` | `113.6 (+83.7)` | ui.editor_playback: playing (+1069ms after action) | `main (37.4%)` | `src/gui/mod.rs:2707` |
| `12:04:19.382` | `UI` | `1` | `2.0% (+0.0)` | `30.0 (+23.7)` | ui.editor_playback: playing | `clotch-video-dxgi (5.9%)` | `src/gui/mod.rs:2707` |
| `12:04:19.276` | `EVENT` | `1` | `2.0% (+0.0)` | `6.3 (+2.5)` | #3 system :: recorder.status (engine, confirmed) \| target=Paused (Clip Viewer) recording=false | `clotch-video-dxgi (5.9%)` | `src/recorder/engine/mod.rs:1109` |
| `12:04:19.275` | `EVENT` | `1` | `2.0% (+0.0)` | `3.7 (+0.2)` | #2 system :: ui.clip_viewer_state (gui, confirmed) \| active=true | `clotch-video-dxgi (5.9%)` | `src/bridge.rs:334` |
| `12:04:19.275` | `UI` | `1` | `2.0% (+0.0)` | `3.5 (+1.4)` | ui.viewer_recorder_pause: paused_for_viewer | `clotch-video-dxgi (5.9%)` | `src/gui/mod.rs:2595` |
| `12:04:19.275` | `UI` | `1` | `2.0% (+0.0)` | `2.2 (-163.3)` | ui.navigate: Clips -> Editor | `clotch-video-dxgi (5.9%)` | `src/gui/mod.rs:891` |
| `12:04:19.254` | `UI` | `1` | `2.0% (-11.9)` | `165.4 (+6.4)` | ui.click: LClick at (300,276) tab=Clips | `clotch-video-dxgi (5.9%)` | `src/gui/mod.rs:2740` |
| `12:04:08.009` | `SPIKE` | `1` | `13.9% (-1.0)` | `159.1 (+34.3)` | Background RAM growth (WS +83.5 MB, Priv +129.6 MB) | `main (30.9%)` | `runtime/background` |
| `12:04:06.951` | `EVENT` | `1` | `14.8% (+0.0)` | `124.8 (+0.5)` | #1 system :: audio.mic_ready (engine, confirmed) \| device_id={0.0.1.00000000}.{d14e7e18-0440... | `main (61.0%)` | `src/audio/engine/mod.rs:375` |
| `12:04:06.949` | `ENGINE` | `1` | `14.8% (+0.0)` | `124.3 (+25.7)` | [ENCODER_INIT] gpu='NVIDIA GeForce RTX 2060' vendor_id=0x10de driver='32.0.16.1714' backend=N... | `main (61.0%)` | `src/recorder/engine/diag.rs:435` |
| `12:04:06.773` | `ENGINE` | `1` | `14.8% (+0.0)` | `98.7 (+23.3)` | [AUDIO_MIC] opened mic device='Microphone (High Definition Audio Device)' id='{0.0.1.00000000... | `main (61.0%)` | `src/audio/engine/win/wasapi_capture.rs:884` |
| `12:04:06.650` | `ENGINE` | `1` | `14.8% (+0.0)` | `75.4 (+0.1)` | [MF_LIFECYCLE] MFStartup initialized once for process | `main (61.0%)` | `src/recorder/engine/mf_runtime.rs:74` |
| `12:04:06.649` | `ENGINE` | `1` | `14.8% (+0.0)` | `75.2 (-0.3)` | [CAPTURE_HEALTH] reason=duplicator_init ctx=Desktop pid=0 hwnd=0x0 hmon=0x10001 hr=0x00000000... | `main (61.0%)` | `src/recorder/engine/diag.rs:139` |
| `12:04:06.775` | `SPIKE` | `1` | `14.8% (+12.9)` | `75.5 (+40.5)` | Background RAM growth (WS +45.4 MB, Priv +86.6 MB) | `main (61.0%)` | `runtime/background` |
| `12:04:06.343` | `EVENT` | `1` | `2.0% (+0.9)` | `35.0 (+4.9)` | #0 system :: recorder.status (engine, confirmed) \| target=Desktop recording=true | `main (7.4%)` | `src/recorder/engine/mod.rs:1040` |
| `12:04:04.363` | `SPIKE` | `1` | `1.0% (+1.0)` | `30.1 (+19.3)` | Background RAM growth (WS +19.3 MB, Priv +2.4 MB) | `#16128 (0.0%)` | `runtime/background` |
| `12:04:03.305` | `SYS` | `1` | `0.0% (+0.0)` | `10.8 (+0.0)` | Live probe armed -> C:\Users\eyuri\Documents\Heavi\clotch_live_probe.md | `-` | `src/dev_probe.rs` |
