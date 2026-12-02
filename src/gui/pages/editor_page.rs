#![allow(dead_code, unused_imports, unused_variables)]
use crate::gui::open_file_in_default_player;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::Sender;
use eframe::egui::{
    self, Align, Color32, ColorImage, CursorIcon, FontId, Id, Key, Layout, Margin, Modifiers, Pos2, Rect,
    RichText, CornerRadius, ScrollArea, Sense, Shape, Stroke, TextureOptions, UiBuilder, Vec2,
};

use crate::audio::AudioInputDeviceInfo;
use crate::bridge::{
    role_column_label_for_game, LiveGameStateSnapshot, LocalLauncherIdentity, UiBridge,
    YearWrappedSummary,
};
use crate::clips::{self, *};
use crate::editor::{
    self, default_edited_output_path, AudioStemMixConfig, CropRect, CutMode, EditJob,
    ResolutionPreset,
};
use crate::gui::components::*;
use crate::gui::theme::*;
use crate::gui::{ClotchGuiApp, UiAsyncMessage, ViewTab};
use crate::recorder::config::{
    AudioMode, Container, Fps, Keybind, KeybindsConfig, Quality, StorageMode,
};
use crate::stats::{GamePeriodStats, MatchStatsRecord, MonthlyStatsSummary};

fn frame_step_and_wall_ms(ed: &EditorViewState) -> (u64, u64, f64) {
    let clip_fps = ed.source_fps.clamp(1, 60) as f64;
    let rate = (ed.playback_speed as f64).clamp(0.25, 2.0);
    let step_ms = ((1000.0 / clip_fps).round() as u64).clamp(16, 250);
    let wall_ms = ((1000.0 / (clip_fps * rate)).round() as u64).clamp(16, 250);
    (step_ms, wall_ms, rate)
}

fn push_play_state(
    ctx: &egui::Context,
    ed: &EditorViewState,
    worker_tx: &Option<Sender<PreviewWorkerCmd>>,
) {
    let cur_ms = (ed.playhead_secs * 1000.0).round() as u64;
    if let Some(ref tx) = worker_tx {
        let _ = tx.send(PreviewWorkerCmd::SetPlayState {
            is_playing: ed.is_playing,
            position_ms: Some(cur_ms),
        });
    }
    if ed.is_playing {
        let (_, wall_ms, _) = frame_step_and_wall_ms(ed);
        ctx.request_repaint_after(Duration::from_millis(wall_ms));
    }
}

impl ClotchGuiApp {
    fn build_dynamic_clip_inspector_data(
        &self,
        clip: &ClipItem,
        dur: f64,
        source_fps: u32,
    ) -> (
        [(String, String); 4],
        Vec<(String, String)>,
        Vec<(String, String)>,
        Vec<(f64, String, String)>,
    ) {
        let game_pretty = pretty_game_title(&clip.game);
        let low_g = game_pretty.to_ascii_lowercase();
        let is_sports = low_g.contains("rocket")
            || low_g.contains("fc")
            || low_g.contains("fifa")
            || low_g.contains("rematch");
        let is_moba = low_g.contains("league") || low_g == "lol" || low_g.contains("dota");
        let is_desktop = crate::stats::models::is_non_game_or_desktop_app(&clip.game)
            || crate::stats::models::is_non_game_or_desktop_app(&low_g);

        let kills_cnt = inferred_clip_kills(clip);
        let mut headshots_cnt = count_verified_headshots_in_markers(&clip.events, kills_cnt);
        let mut deaths_cnt = 0u32;
        let mut goals_cnt = 0u32;
        let mut saves_cnt = 0u32;
        let mut assists_cnt = 0u32;
        let mut shots_cnt = 0u32;
        let mut multikills_cnt = 0u32;
        let mut objectives_cnt = 0u32;
        let mut demos_cnt = 0u32;

        let mut event_rows: Vec<(f64, String, String)> = Vec::new();
        for ev in &clip.events {
            let t_sec = (ev.offset_ms() as f64 / 1000.0).clamp(0.0, dur);
            let k_low = ev.kind.trim().to_ascii_lowercase();
            let (ev_title, ev_detail) = if k_low.contains("aerial_goal") {
                goals_cnt += 1;
                shots_cnt += 1;
                ("Goal".to_string(), "Aerial".to_string())
            } else if k_low.contains("overtime_goal") {
                goals_cnt += 1;
                shots_cnt += 1;
                ("Goal".to_string(), "Overtime winner".to_string())
            } else if k_low.contains("long_goal") {
                goals_cnt += 1;
                shots_cnt += 1;
                ("Goal".to_string(), "Long goal".to_string())
            } else if k_low.contains("double_tap") {
                goals_cnt += 1;
                shots_cnt += 1;
                ("Goal".to_string(), "Double tap".to_string())
            } else if k_low.contains("goal") {
                goals_cnt += 1;
                shots_cnt += 1;
                ("Goal".to_string(), if !clip.map.is_empty() && clip.map != "Unknown" { clip.map.clone() } else { "Scored".to_string() })
            } else if k_low.contains("epic_save") {
                saves_cnt += 1;
                ("Save".to_string(), "Epic save".to_string())
            } else if k_low.contains("save") || k_low.contains("savior") {
                saves_cnt += 1;
                ("Save".to_string(), "Goalie save".to_string())
            } else if k_low.contains("assist") || k_low.contains("playmaker") {
                assists_cnt += 1;
                ("Assist".to_string(), "Team play".to_string())
            } else if k_low.contains("demolish") || k_low.contains("exterminat") {
                demos_cnt += 1;
                ("Demo".to_string(), "Opponent".to_string())
            } else if k_low.contains("headshot") || k_low == "hs" {
                ("Headshot".to_string(), "Clean shot".to_string())
            } else if k_low.contains("ace") || k_low.contains("penta") {
                multikills_cnt += 1;
                ("Ace".to_string(), "Team wipe".to_string())
            } else if k_low.contains("clutch") {
                ("Clutch".to_string(), "Round won".to_string())
            } else if k_low.contains("multi") || k_low.contains("triple") || k_low.contains("quad") || k_low.contains("double") {
                multikills_cnt += 1;
                ("Multikill".to_string(), ev.kind.clone())
            } else if k_low.contains("dragon") || k_low.contains("baron") || k_low.contains("herald") || k_low.contains("objective") || k_low.contains("defus") || k_low.contains("plant") {
                objectives_cnt += 1;
                ("Objective".to_string(), ev.kind.clone())
            } else if k_low.contains("death") || k_low.contains("died") {
                deaths_cnt += 1;
                ("Death".to_string(), "Knocked out".to_string())
            } else if matches!(k_low.as_str(), "player.kill" | "kill" | "first_blood" | "workshop.kill" | "champion_kill") {
                let w = ev.weapon.as_deref().unwrap_or(&clip.weapon);
                let det = if !w.trim().is_empty() && w != "Unknown" {
                    if ev.headshot == Some(true) {
                        format!("{w} (HS)")
                    } else {
                        w.to_string()
                    }
                } else if ev.headshot == Some(true) {
                    "Headshot kill".to_string()
                } else {
                    "Kill".to_string()
                };
                ("Kill".to_string(), det)
            } else {
                (clip.tag.clone(), ev.kind.clone())
            };
            event_rows.push((t_sec, ev_title, ev_detail));
        }

        if event_rows.is_empty() {
            let tag_str = if clip.tag.trim().is_empty() {
                "Highlight".to_string()
            } else {
                clip.tag.clone()
            };
            let det_str = if !clip.weapon.is_empty() && clip.weapon != "Unknown" {
                clip.weapon.clone()
            } else if !clip.map.is_empty() && clip.map != "Unknown" {
                clip.map.clone()
            } else {
                game_pretty.clone()
            };
            event_rows.push(((dur * 0.5).clamp(0.0, dur), tag_str, det_str));
        }

        headshots_cnt = headshots_cnt.min(kills_cnt);
        if is_sports && goals_cnt == 0 && clip.primary_highlight == CanonicalHighlightKind::Goal {
            goals_cnt = 1;
        }
        if is_sports && saves_cnt == 0 && clip.primary_highlight == CanonicalHighlightKind::Save {
            saves_cnt = 1;
        }
        if is_sports && goals_cnt < 3 && clip.primary_highlight == CanonicalHighlightKind::HatTrick {
            goals_cnt = 3;
        }
        if is_sports && shots_cnt < goals_cnt {
            shots_cnt = goals_cnt;
        }

        let kpis: [(String, String); 4] = if is_sports {
            [
                (goals_cnt.to_string(), "Goals".to_string()),
                (assists_cnt.to_string(), "Assists".to_string()),
                (saves_cnt.to_string(), "Saves".to_string()),
                (shots_cnt.to_string(), "Shots".to_string()),
            ]
        } else if is_moba {
            [
                (kills_cnt.to_string(), "Kills".to_string()),
                (assists_cnt.to_string(), "Assists".to_string()),
                (multikills_cnt.to_string(), "Multikills".to_string()),
                (objectives_cnt.to_string(), "Objectives".to_string()),
            ]
        } else if is_desktop {
            [
                (event_rows.len().to_string(), "Events".to_string()),
                (format_mm_ss(dur), "Length".to_string()),
                (format!("{source_fps}"), "FPS".to_string()),
                (if clip.has_separate_stems { "Multi track".to_string() } else { "Stereo".to_string() }, "Audio".to_string()),
            ]
        } else {
            let hs_pct = if kills_cnt > 0 {
                ((headshots_cnt as f64 / kills_cnt as f64) * 100.0).round() as u32
            } else {
                0
            };
            [
                (kills_cnt.to_string(), "Kills".to_string()),
                (headshots_cnt.to_string(), "Headshots".to_string()),
                (deaths_cnt.to_string(), "Deaths".to_string()),
                (format!("{hs_pct}%"), "Headshot %".to_string()),
            ]
        };

        let map_val = if !clip.map.trim().is_empty() && clip.map != "Unknown" {
            clip.map.clone()
        } else {
            "N/A".to_string()
        };
        let norm_mode = crate::stats::models::normalize_game_mode(&clip.game, &clip.mode);
        let mode_val = if !norm_mode.is_empty() {
            norm_mode
        } else {
            "N/A".to_string()
        };
        let weapon_or_hero = if !clip.weapon.trim().is_empty() && clip.weapon != "Unknown" {
            clip.weapon.clone()
        } else {
            "N/A".to_string()
        };
        let highlight_label = if !clip.tag.trim().is_empty() {
            clip.tag.clone()
        } else {
            clip.primary_highlight.display_tag().to_string()
        };

        let (match_rows, player_rows) = if is_desktop {
            let app_label = if game_pretty.trim().is_empty() {
                "Desktop".to_string()
            } else {
                game_pretty
            };
            let audio_label = if clip.has_separate_stems {
                format!(
                    "{} separate tracks",
                    clip.stems.len().max(clip.stem_names.len()).max(2)
                )
            } else {
                "Single mix".to_string()
            };
            (
                vec![
                    ("Type".to_string(), mode_val),
                    ("Trigger".to_string(), highlight_label),
                    ("Events".to_string(), event_rows.len().to_string()),
                    ("Length".to_string(), format_mm_ss(dur)),
                ],
                vec![
                    ("App".to_string(), app_label),
                    ("Audio".to_string(), audio_label),
                    ("FPS".to_string(), format!("{source_fps} FPS")),
                    ("Status".to_string(), "Saved".to_string()),
                ],
            )
        } else if is_sports {
            (
                vec![
                    ("Playlist".to_string(), mode_val),
                    ("Arena".to_string(), map_val),
                    ("Category".to_string(), highlight_label),
                    ("Result".to_string(), if goals_cnt > 0 { "Goal scored".to_string() } else { "Saved".to_string() }),
                ],
                vec![
                    ("Game".to_string(), game_pretty),
                    ("Car / Setup".to_string(), weapon_or_hero),
                    ("Goals + Saves".to_string(), (goals_cnt + saves_cnt).to_string()),
                    ("Demos".to_string(), demos_cnt.to_string()),
                ],
            )
        } else if is_moba {
            (
                vec![
                    ("Map".to_string(), map_val),
                    ("Mode".to_string(), mode_val),
                    ("Highlight".to_string(), highlight_label),
                    ("Objectives".to_string(), objectives_cnt.to_string()),
                ],
                vec![
                    ("Champion / Hero".to_string(), weapon_or_hero),
                    ("Kills".to_string(), kills_cnt.to_string()),
                    ("Assists".to_string(), assists_cnt.to_string()),
                    ("Multikills".to_string(), multikills_cnt.to_string()),
                ],
            )
        } else {
            (
                vec![
                    ("Map".to_string(), map_val),
                    ("Mode".to_string(), mode_val),
                    ("Highlight".to_string(), highlight_label),
                    ("Length".to_string(), format_mm_ss(dur)),
                ],
                vec![
                    ("Weapon".to_string(), weapon_or_hero),
                    ("Kills".to_string(), kills_cnt.to_string()),
                    ("Headshots".to_string(), headshots_cnt.to_string()),
                    ("Game".to_string(), game_pretty),
                ],
            )
        };

        (kpis, match_rows, player_rows, event_rows)
    }

    fn ensure_editor_inspector_cache(&mut self, clip: &ClipItem, dur: f64) {
        let Some(ref ed) = self.editor_state else {
            return;
        };
        let need_rebuild = ed.cached_inspector.as_ref().is_none_or(|c| {
            c.clip_id != clip.id
                || c.source_fps != ed.source_fps
                || c.source_w != ed.source_width
                || c.source_h != ed.source_height
                || c.has_separate_stems != clip.has_separate_stems
                || c.stem_len != ed.stems.len()
        });
        if !need_rebuild {
            return;
        }
        let src_fps = ed.source_fps;
        let src_w = ed.source_width;
        let src_h = ed.source_height;
        let file_size_mb = ed.file_size_mb;
        let audio_summary = if !ed.stems.is_empty() {
            ed.stems
                .iter()
                .map(|s| s.label.as_str())
                .collect::<Vec<_>>()
                .join(" · ")
        } else {
            "Game · Mic".to_string()
        };
        let (kpis, match_rows, player_rows, raw_events) =
            self.build_dynamic_clip_inspector_data(clip, dur, src_fps);
        let shaped_title = crate::gui::components::shape_arabic_for_egui(&clip.display_title);
        let game_pretty = pretty_game_title(&clip.game);
        let is_desktop = crate::stats::models::is_non_game_or_desktop_app(&clip.game);
        let norm_sub_mode = crate::stats::models::normalize_game_mode(&clip.game, &clip.mode);
        let mode_or_map = if !norm_sub_mode.is_empty() && !is_desktop {
            norm_sub_mode
        } else if !clip.map.is_empty() && clip.map != "Unknown" && !is_desktop {
            clip.map.clone()
        } else {
            clip.tag.clone()
        };
        let sub_header = format!("{game_pretty} · {mode_or_map} · {}", clip.date_label);
        let file_rows = [
            ("Length".to_string(), format_mm_ss(dur)),
            ("Size".to_string(), format!("{:.0} MB", file_size_mb.max(1.0))),
            ("Quality".to_string(), format!("{src_w}×{src_h} · {src_fps} fps")),
            ("Audio".to_string(), audio_summary),
        ];
        let event_rows = raw_events
            .into_iter()
            .map(|(t, k, d)| (t, format_mm_ss(t), k, d))
            .collect();
        let data = Arc::new(CachedInspectorData {
            clip_id: clip.id,
            source_fps: src_fps,
            source_w: src_w,
            source_h: src_h,
            has_separate_stems: clip.has_separate_stems,
            stem_len: ed.stems.len(),
            favorite: clip.favorite,
            shaped_title,
            sub_header,
            is_desktop,
            kpis,
            match_rows,
            player_rows,
            event_rows,
            file_rows,
        });
        if let Some(ref mut ed_mut) = self.editor_state {
            ed_mut.cached_inspector = Some(data);
        }
    }

    pub(crate) fn render_editor_view(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        c: ThemeColors,
    ) {
        let Some(clip_id) = self.editor_state.as_ref().map(|e| e.clip_id) else {
            self.view = ViewTab::Clips;
            return;
        };

        let Some(clip) = self.clips.iter().find(|cl| cl.id == clip_id).cloned() else {
            self.close_editor_session();
            self.view = ViewTab::Clips;
            return;
        };

        let worker_tx = self.ensure_editor_preview_worker(clip.id, clip.file_path.clone(), ctx);

        let mut close_editor = false;
        let mut switch_to_inspect = false;
        let mut switch_to_editor = false;
        let mut toggle_fav_clicked = false;
        let mut share_clip_clicked = false;
        let mut trigger_save = false;
        let mut trigger_save_parts = false;
        let mut cancel_save = false;
        let mut export_stems_path: Option<PathBuf> = None;
        let mut open_in_folder: Option<PathBuf> = None;
        let mut play_in_app: Option<PathBuf> = None;
        let mut dispatch_preview_ms: Option<u64> = None;

        let dur = clip.duration_secs.max(1.0);

        if let Some(ref mut ed) = self.editor_state {
            let bounds_changed = (ed.segment_model.duration_secs - dur).abs() > 1e-6
                || (ed.segment_model.trim_start_secs - ed.trim_start_secs).abs() > 1e-6
                || (ed.segment_model.trim_end_secs - ed.trim_end_secs).abs() > 1e-6;
            if bounds_changed {
                ed.segment_model.duration_secs = dur;
                ed.segment_model
                    .set_trim_bounds(ed.trim_start_secs, ed.trim_end_secs);
                ed.sync_from_segment_model();
            }
            ed.playhead_secs = ed.playhead_secs.clamp(0.0, dur);
            let _ = ed.sync_preview_audio_state();

            let can_handle_keys =
                !ctx.wants_keyboard_input() && self.recording_keybind_slot.is_none();
            if can_handle_keys {
                let mut seek_changed = false;
                let mut pause_sync = false;
                let frame_step = 1.0 / (ed.source_fps.max(15) as f64);
                ctx.input(|i| {
                    if !ed.inspect_mode && i.modifiers.ctrl && !i.modifiers.alt && i.key_pressed(Key::Z) {
                        if i.modifiers.shift {
                            if ed.redo_segment_edit() {
                                ed.persist_project_state();
                            }
                        } else if ed.undo_segment_edit() {
                            ed.persist_project_state();
                        }
                    } else if !ed.inspect_mode && i.modifiers.ctrl && !i.modifiers.alt && i.key_pressed(Key::Y) {
                        if ed.redo_segment_edit() {
                            ed.persist_project_state();
                        }
                    } else if !ed.inspect_mode && !i.modifiers.ctrl && !i.modifiers.alt && i.key_pressed(Key::S) {
                        if ed.is_playing {
                            ed.is_playing = false;
                            ed.last_play_tick = None;
                            pause_sync = true;
                        }
                        if ed.chop_here(dur) {
                            ed.persist_project_state();
                        }
                    } else if !ed.inspect_mode
                        && !i.modifiers.ctrl
                        && !i.modifiers.alt
                        && (i.key_pressed(Key::Delete) || i.key_pressed(Key::Backspace))
                    {
                        if ed.yeet_piece(dur) {
                            seek_changed = true;
                            ed.persist_project_state();
                        }
                    } else if i.key_pressed(Key::ArrowLeft) {
                        let step = if i.modifiers.shift { 1.0 } else { frame_step };
                        ed.playhead_secs =
                            (ed.playhead_secs - step).clamp(ed.trim_start_secs, ed.trim_end_secs);
                        seek_changed = true;
                    } else if i.key_pressed(Key::ArrowRight) {
                        let step = if i.modifiers.shift { 1.0 } else { frame_step };
                        ed.playhead_secs =
                            (ed.playhead_secs + step).clamp(ed.trim_start_secs, ed.trim_end_secs);
                        seek_changed = true;
                    } else if i.key_pressed(Key::Home) {
                        ed.playhead_secs = ed.trim_start_secs;
                        ed.view_start_secs = 0.0;
                        seek_changed = true;
                    } else if i.key_pressed(Key::End) {
                        ed.playhead_secs = ed.trim_end_secs;
                        let (vs, ve) = ed.visible_window(dur);
                        let span = ve - vs;
                        ed.view_start_secs = (dur - span).max(0.0);
                        seek_changed = true;
                    }
                });
                if pause_sync {
                    let cur_ms = (ed.playhead_secs * 1000.0).round() as u64;
                    if let Some(ref tx) = worker_tx {
                        let _ = tx.send(PreviewWorkerCmd::SetPlayState {
                            is_playing: false,
                            position_ms: Some(cur_ms),
                        });
                    }
                }
                if seek_changed {
                    let target_ms = (ed.playhead_secs * 1000.0).round() as u64;
                    ed.pending_preview_ms = Some((target_ms, Instant::now()));
                    if let Some(ref tx) = worker_tx {
                        let _ = tx.send(PreviewWorkerCmd::SeekAudio { target_ms });
                    }
                }
            }
            let space_pressed = can_handle_keys && ctx.input(|i| i.key_pressed(Key::Space));
            if space_pressed {
                ed.is_playing = !ed.is_playing;
                if ed.is_playing {
                    let kept = ed.kept_segments_ms(dur);
                    let first_start = kept
                        .first()
                        .map(|&(s, _)| s as f64 / 1000.0)
                        .unwrap_or(ed.trim_start_secs);
                    let last_end = kept
                        .last()
                        .map(|&(_, e)| e as f64 / 1000.0)
                        .unwrap_or(ed.trim_end_secs);
                    if ed.playhead_secs >= last_end - 0.05 || ed.playhead_secs < first_start {
                        ed.playhead_secs = first_start;
                    } else if ed.segment_model.is_deleted_at(ed.playhead_secs) {
                        if let Some(nt) = ed.segment_model.next_kept_time(ed.playhead_secs) {
                            ed.playhead_secs = nt;
                        }
                    }
                    ed.last_play_tick = Some(Instant::now());
                } else {
                    ed.last_play_tick = None;
                }
                let cur_ms = (ed.playhead_secs * 1000.0).round() as u64;
                if let Some(ref tx) = worker_tx {
                    let _ = tx.send(PreviewWorkerCmd::SetPlayState {
                        is_playing: ed.is_playing,
                        position_ms: Some(cur_ms),
                    });
                }
            }

            if ed.is_playing {
                let now = Instant::now();
                let dt = ed
                    .last_play_tick
                    .map(|t| now.saturating_duration_since(t).as_secs_f64().clamp(0.0, 0.30))
                    .unwrap_or(0.016);
                ed.last_play_tick = Some(now);
                ed.is_buffering = ed.preview_texture.is_none();

                let mut cut_jump = false;
                if !ed.is_buffering {
                    let rate = (ed.playback_speed as f64).clamp(0.25, 2.0);
                    let mut adv = dt * rate;
                    let segs_now = ed.compute_segments(dur);
                    let cur = ed.playhead_secs;
                    if let Some((_, _, e, _)) = segs_now
                        .iter()
                        .find(|(_, s0, e0, d)| !*d && cur >= *s0 - 0.005 && cur < *e0)
                    {
                        let room = *e - cur;
                        if adv >= room {
                            if let Some((_, ns, _, _)) = segs_now
                                .iter()
                                .find(|(_, ns0, _, d)| !*d && *ns0 >= *e - 0.005)
                            {
                                if *ns > *e + 0.001 {
                                    ed.playhead_secs = *ns + (adv - room);
                                    ed.last_preview_req_ms = None;
                                    cut_jump = true;
                                    adv = 0.0;
                                }
                            }
                        }
                    }
                    ed.playhead_secs += adv;
                }

                let segs = ed.compute_segments(dur);
                let mut jumped_over_deleted = cut_jump;
                if ed.segment_model.is_deleted_at(ed.playhead_secs) {
                    if let Some((_, next_s, _, _)) = segs
                        .iter()
                        .find(|(_, ns, _, ndel)| !*ndel && *ns >= ed.playhead_secs - 0.005)
                    {
                        ed.playhead_secs = *next_s;
                        ed.last_preview_req_ms = None;
                        jumped_over_deleted = true;
                    } else {
                        ed.playhead_secs = segs
                            .iter()
                            .find(|(_, _, _, ndel)| !*ndel)
                            .map(|(_, fs, _, _)| *fs)
                            .unwrap_or(ed.trim_start_secs);
                        ed.is_playing = false;
                        ed.last_play_tick = None;
                        ed.last_preview_req_ms = None;
                        jumped_over_deleted = true;
                    }
                }

                let stop_bound = segs
                    .iter()
                    .rev()
                    .find(|(_, _, _, is_del)| !*is_del)
                    .map(|(_, _, e_sec, _)| *e_sec)
                    .unwrap_or(ed.trim_end_secs);

                if ed.playhead_secs >= stop_bound {
                    ed.playhead_secs = segs
                        .iter()
                        .find(|(_, _, _, is_del)| !*is_del)
                        .map(|(_, s_sec, _, _)| *s_sec)
                        .unwrap_or(ed.trim_start_secs);
                    ed.is_playing = false;
                    ed.last_play_tick = None;
                    jumped_over_deleted = true;
                }

                if jumped_over_deleted {
                    let sync_ms = (ed.playhead_secs * 1000.0).round() as u64;
                    if let Some(ref tx) = worker_tx {
                        let _ = tx.send(PreviewWorkerCmd::SetPlayState {
                            is_playing: ed.is_playing,
                            position_ms: Some(sync_ms),
                        });
                    }
                }

                let target_ms = (ed.playhead_secs * 1000.0).round() as u64;
                let (step_ms, frame_wall_ms, rate) = frame_step_and_wall_ms(ed);
                let should_dispatch = match ed.last_preview_req_ms {
                    None => true,
                    Some(last) if jumped_over_deleted => last != target_ms,
                    Some(last) => {
                        target_ms >= last.saturating_add(step_ms)
                            || last.saturating_sub(target_ms) > 150
                    }
                };
                if should_dispatch && !ed.preview_frame_inflight.load(Ordering::Acquire) {
                    ed.last_preview_req_ms = Some(target_ms);
                    dispatch_preview_ms = Some(target_ms);
                }
                let wake_ms = match ed.last_preview_req_ms {
                    Some(last) if dispatch_preview_ms.is_none() => {
                        let next_pts = last.saturating_add(step_ms);
                        let rem_wall =
                            ((next_pts.saturating_sub(target_ms) as f64) / rate).round() as u64;
                        rem_wall.clamp(16, frame_wall_ms)
                    }
                    _ => frame_wall_ms,
                };
                ctx.request_repaint_after(Duration::from_millis(wake_ms));
            } else if let Some((target_ms, queued_at)) = ed.pending_preview_ms {
                let is_dragging = ed.dragging_handle.is_some()
                    || ed.dragging_crop_handle.is_some()
                    || ed.dragging_split_idx.is_some();
                if queued_at.elapsed() >= Duration::from_millis(16) || !is_dragging {
                    if !ed.preview_frame_inflight.load(Ordering::Acquire) {
                        ed.pending_preview_ms = None;
                        ed.last_preview_req_ms = Some(target_ms);
                        dispatch_preview_ms = Some(target_ms);
                    }
                } else {
                    let rem = Duration::from_millis(16)
                        .saturating_sub(queued_at.elapsed())
                        .max(Duration::from_millis(4));
                    ctx.request_repaint_after(rem);
                }
            } else if ed.preview_texture.is_none()
                && !ed.preview_frame_inflight.load(Ordering::Acquire)
            {
                let target_ms = (ed.playhead_secs * 1000.0).round() as u64;
                if ed.last_preview_req_ms != Some(target_ms) {
                    ed.last_preview_req_ms = Some(target_ms);
                    dispatch_preview_ms = Some(target_ms);
                }
            }
        }

        if let Some(ms) = dispatch_preview_ms {
            if let (Some(ref ed), Some(ref tx)) = (&self.editor_state, &worker_tx) {
                let (pw, ph) = ed.target_vp();
                ed.preview_frame_inflight.store(true, Ordering::Release);
                let _ = tx.send(PreviewWorkerCmd::DecodeAt {
                    target_ms: ms,
                    width: pw,
                    height: ph,
                });
            } else {
                self.request_editor_preview_frame(clip_id, clip.file_path.clone(), ms, ctx);
            }
        }

        let is_inspect_mode = self
            .editor_state
            .as_ref()
            .map_or(false, |e| e.inspect_mode);

        if !is_inspect_mode {
            let need_assets = self
                .editor_state
                .as_ref()
                .map_or(false, |e| !e.deferred_assets_requested);
            if need_assets {
                if let Some(ref mut ed) = self.editor_state {
                    ed.deferred_assets_requested = true;
                }
                self.request_editor_keyframes(clip_id, clip.file_path.clone(), ctx);
            }
        }

        if is_inspect_mode {
            self.ensure_editor_inspector_cache(&clip, dur);
            let ins_arc = self
                .editor_state
                .as_ref()
                .and_then(|e| e.cached_inspector.clone());

            ScrollArea::vertical()
                .id_salt("clotch_clip_inspector_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let Some(ref mut ed) = self.editor_state else {
                        return;
                    };

                    ui.horizontal(|ui| {
                        if text_action_link(ui, "< All clips", c.text_2, c.text).clicked() {
                            close_editor = true;
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 16.0;
                            let open_ed_btn = ui.add_sized(
                                Vec2::new(112.0, 30.0),
                                egui::Button::new(
                                    RichText::new("Edit clip")
                                        .size(12.0)
                                        .color(Color32::WHITE),
                                )
                                .fill(c.accent)
                                .stroke(Stroke::NONE)
                                .rounding(CornerRadius::same(2)),
                            );
                            if open_ed_btn.clicked() {
                                switch_to_editor = true;
                            }
                            if text_action_link(ui, "Share", c.text_2, c.text).clicked() {
                                share_clip_clicked = true;
                            }
                            let fav_lbl = if clip.favorite {
                                "Favorited"
                            } else {
                                "Favorite"
                            };
                            let fav_col = if clip.favorite { c.accent } else { c.text_2 };
                            if text_action_link(ui, fav_lbl, fav_col, c.text).clicked() {
                                toggle_fav_clicked = true;
                            }
                        });
                    });

                    ui.add_space(18.0);

                    let total_w = ui.available_width().max(640.0);
                    let col_gap = 36.0;
                    let left_w = ((total_w - col_gap) * 0.45).max(280.0);
                    let right_w = (total_w - col_gap - left_w).max(300.0);

                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = col_gap;

                        ui.allocate_ui_with_layout(
                            Vec2::new(left_w, 0.0),
                            Layout::top_down(Align::Min),
                            |ui| {
                                let thumb_tex = self.thumb_cache.get(clip.id);
                                let vid_ar = if ed.source_width > 0
                                    && ed.source_height > 0
                                    && (ed.source_width != 1920 || ed.source_height != 1080)
                                {
                                    (ed.source_width as f32 / ed.source_height as f32)
                                        .clamp(0.2, 5.0)
                                } else if let Some((_, tex)) = ed.preview_texture.as_ref() {
                                    let [tw, th] = tex.size();
                                    ((tw.max(1) as f32) / (th.max(1) as f32)).clamp(0.2, 5.0)
                                } else if let Some(tex) = thumb_tex {
                                    let [tw, th] = tex.size();
                                    ((tw.max(1) as f32) / (th.max(1) as f32)).clamp(0.2, 5.0)
                                } else {
                                    (ed.source_width.max(1) as f32 / ed.source_height.max(1) as f32)
                                        .clamp(0.2, 5.0)
                                };
                                let base_h = (left_w * 9.0 / 16.0).round();
                                let stage_h = if vid_ar < 0.95 {
                                    (left_w / vid_ar).round().clamp(base_h, 540.0)
                                } else {
                                    base_h
                                };
                                let (stage_rect, stage_resp) = ui.allocate_exact_size(
                                    Vec2::new(left_w, stage_h),
                                    Sense::click(),
                                );
                                ui.painter().rect_filled(
                                    stage_rect,
                                    CornerRadius::ZERO,
                                    c.stage_bg,
                                );

                                let bar_h = 34.0;
                                let bar_rect = Rect::from_min_max(
                                    Pos2::new(stage_rect.min.x, stage_rect.max.y - bar_h),
                                    stage_rect.max,
                                );
                                let vid_area = if vid_ar < 0.95 {
                                    Rect::from_min_max(
                                        stage_rect.min,
                                        Pos2::new(
                                            stage_rect.max.x,
                                            (bar_rect.min.y).max(stage_rect.min.y + 40.0),
                                        ),
                                    )
                                } else {
                                    stage_rect
                                };
                                let aw = vid_area.width().max(1.0);
                                let ah = vid_area.height().max(1.0);
                                let (vw, vh) = if aw / ah > vid_ar {
                                    (ah * vid_ar, ah)
                                } else {
                                    (aw, aw / vid_ar)
                                };
                                ed.update_vp_from_rect(vw, vh, ctx.pixels_per_point());
                                let preview_tex_id = ed
                                    .preview_texture
                                    .as_ref()
                                    .map(|(_, tex)| tex.id())
                                    .or_else(|| thumb_tex.map(|tex| tex.id()));
                                if let Some(tid) = preview_tex_id {
                                    let vid_rect = Rect::from_center_size(
                                        vid_area.center(),
                                        Vec2::new(vw, vh),
                                    );
                                    ui.painter().image(
                                        tid,
                                        vid_rect,
                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                }
                                ui.painter().rect_filled(
                                    bar_rect,
                                    CornerRadius::ZERO,
                                    Color32::from_rgba_unmultiplied(12, 12, 14, 195),
                                );

                                let prog_frac =
                                    (ed.playhead_secs / dur.max(0.1)).clamp(0.0, 1.0) as f32;
                                let prog_line = Rect::from_min_size(
                                    Pos2::new(stage_rect.min.x, bar_rect.min.y),
                                    Vec2::new(stage_rect.width() * prog_frac, 2.0),
                                );
                                ui.painter()
                                    .rect_filled(prog_line, CornerRadius::ZERO, c.accent);

                                let play_lbl = if ed.is_playing { "Pause" } else { "Play" };
                                ui.painter().text(
                                    Pos2::new(bar_rect.min.x + 12.0, bar_rect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    play_lbl,
                                    FontId::proportional(12.0),
                                    c.text,
                                );
                                let time_key = (
                                    ed.playhead_secs.max(0.0).round() as u64,
                                    dur.max(0.0).round() as u64,
                                );
                                if ed.cached_stage_time_key != time_key {
                                    ed.cached_stage_time_key = time_key;
                                    ed.cached_stage_time_text = format!(
                                        "{} / {}",
                                        format_mm_ss(ed.playhead_secs),
                                        format_mm_ss(dur)
                                    );
                                }
                                ui.painter().text(
                                    Pos2::new(bar_rect.max.x - 12.0, bar_rect.center().y),
                                    egui::Align2::RIGHT_CENTER,
                                    &ed.cached_stage_time_text,
                                    FontId::monospace(11.5),
                                    c.text,
                                );

                                ui.painter().rect_stroke(
                                    stage_rect,
                                    CornerRadius::ZERO,
                                    Stroke::new(1.0_f32, c.border), egui::StrokeKind::Middle,);

                                if stage_resp.hovered() {
                                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                                }
                                if stage_resp.clicked() {
                                    if let Some(pos) = stage_resp.interact_pointer_pos() {
                                        if pos.y >= bar_rect.min.y - 6.0 && pos.x > bar_rect.min.x + 56.0 {
                                            let norm = ((pos.x - stage_rect.min.x)
                                                / stage_rect.width().max(1.0))
                                            .clamp(0.0, 1.0)
                                                as f64;
                                            ed.playhead_secs = (norm * dur).clamp(0.0, dur);
                                            let target_ms =
                                                (ed.playhead_secs * 1000.0).round() as u64;
                                            ed.pending_preview_ms =
                                                Some((target_ms, Instant::now()));
                                            if let Some(ref tx) = worker_tx {
                                                let _ = tx.send(PreviewWorkerCmd::SeekAudio {
                                                    target_ms,
                                                });
                                            }
                                        } else {
                                            ed.is_playing = !ed.is_playing;
                                            if ed.is_playing {
                                                if ed.playhead_secs >= dur - 0.05 {
                                                    ed.playhead_secs = 0.0;
                                                }
                                                ed.last_play_tick = Some(Instant::now());
                                            } else {
                                                ed.last_play_tick = None;
                                            }
                                            push_play_state(ctx, ed, &worker_tx);
                                        }
                                    }
                                }

                                ui.add_space(22.0);
                                ui.label(RichText::new("File").size(11.5).color(c.text_3));
                                ui.add_space(8.0);

                                if let Some(ref ins) = ins_arc {
                                    for (k_lbl, v_lbl) in &ins.file_rows {
                                        let (r_rect, _) = ui.allocate_exact_size(
                                            Vec2::new(left_w, 32.0),
                                            Sense::hover(),
                                        );
                                        ui.painter().text(
                                            Pos2::new(r_rect.min.x, r_rect.center().y),
                                            egui::Align2::LEFT_CENTER,
                                            k_lbl,
                                            FontId::proportional(12.0),
                                            c.text_2,
                                        );
                                        ui.painter().text(
                                            Pos2::new(r_rect.max.x, r_rect.center().y),
                                            egui::Align2::RIGHT_CENTER,
                                            v_lbl,
                                            FontId::proportional(12.0),
                                            c.text,
                                        );
                                        ui.painter().hline(
                                            r_rect.x_range(),
                                            r_rect.max.y,
                                            Stroke::new(1.0_f32, c.border),
                                        );
                                    }
                                }
                            },
                        );

                        ui.allocate_ui_with_layout(
                            Vec2::new(right_w, 0.0),
                            Layout::top_down(Align::Min),
                            |ui| {
                                let Some(ref ins) = ins_arc else {
                                    return;
                                };
                                ui.label(
                                    RichText::new(ins.shaped_title.as_str())
                                        .size(22.0)
                                        .color(c.text),
                                );
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(ins.sub_header.as_str())
                                        .size(12.5)
                                        .color(c.text_2),
                                );

                                ui.add_space(18.0);

                                let kpi_h = 74.0;
                                let (kpi_rect, _) = ui.allocate_exact_size(
                                    Vec2::new(right_w, kpi_h),
                                    Sense::hover(),
                                );
                                ui.painter().hline(
                                    kpi_rect.x_range(),
                                    kpi_rect.min.y,
                                    Stroke::new(1.0_f32, c.border),
                                );
                                ui.painter().hline(
                                    kpi_rect.x_range(),
                                    kpi_rect.max.y,
                                    Stroke::new(1.0_f32, c.border),
                                );
                                let cell_w = right_w / 4.0;
                                for (i, (val_s, lbl_s)) in ins.kpis.iter().enumerate() {
                                    let cx0 = kpi_rect.min.x + (i as f32) * cell_w;
                                    if i > 0 {
                                        ui.painter().vline(
                                            cx0,
                                            kpi_rect.y_range(),
                                            Stroke::new(1.0_f32, c.border),
                                        );
                                    }
                                    let pad_x = if i == 0 { 0.0 } else { 14.0 };
                                    ui.painter().text(
                                        Pos2::new(cx0 + pad_x, kpi_rect.min.y + 24.0),
                                        egui::Align2::LEFT_CENTER,
                                        val_s,
                                        FontId::proportional(21.0),
                                        c.text,
                                    );
                                    ui.painter().text(
                                        Pos2::new(cx0 + pad_x, kpi_rect.min.y + 52.0),
                                        egui::Align2::LEFT_CENTER,
                                        lbl_s,
                                        FontId::proportional(11.5),
                                        c.text_3,
                                    );
                                }

                                ui.add_space(24.0);

                                let sub_gap = 28.0;
                                let sub_col_w = ((right_w - sub_gap) * 0.5).max(120.0);
                                ui.horizontal_top(|ui| {
                                    ui.spacing_mut().item_spacing.x = sub_gap;
                                    let left_sec_hdr = if ins.is_desktop { "Session" } else { "Match" };
                                    let right_sec_hdr = if ins.is_desktop { "App" } else { "Player" };
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(sub_col_w, 0.0),
                                        Layout::top_down(Align::Min),
                                        |ui| {
                                            ui.label(
                                                RichText::new(left_sec_hdr)
                                                    .size(11.5)
                                                    .color(c.text_3),
                                            );
                                            ui.add_space(6.0);
                                            for (k_s, v_s) in &ins.match_rows {
                                                let (rr, _) = ui.allocate_exact_size(
                                                    Vec2::new(sub_col_w, 32.0),
                                                    Sense::hover(),
                                                );
                                                ui.painter().text(
                                                    Pos2::new(rr.min.x, rr.center().y),
                                                    egui::Align2::LEFT_CENTER,
                                                    k_s,
                                                    FontId::proportional(12.0),
                                                    c.text_2,
                                                );
                                                ui.painter().text(
                                                    Pos2::new(rr.max.x, rr.center().y),
                                                    egui::Align2::RIGHT_CENTER,
                                                    v_s,
                                                    FontId::proportional(12.0),
                                                    c.text,
                                                );
                                                ui.painter().hline(
                                                    rr.x_range(),
                                                    rr.max.y,
                                                    Stroke::new(1.0_f32, c.border),
                                                );
                                            }
                                        },
                                    );

                                    ui.allocate_ui_with_layout(
                                        Vec2::new(sub_col_w, 0.0),
                                        Layout::top_down(Align::Min),
                                        |ui| {
                                            ui.label(
                                                RichText::new(right_sec_hdr)
                                                    .size(11.5)
                                                    .color(c.text_3),
                                            );
                                            ui.add_space(6.0);
                                            for (k_s, v_s) in &ins.player_rows {
                                                let (rr, _) = ui.allocate_exact_size(
                                                    Vec2::new(sub_col_w, 32.0),
                                                    Sense::hover(),
                                                );
                                                ui.painter().text(
                                                    Pos2::new(rr.min.x, rr.center().y),
                                                    egui::Align2::LEFT_CENTER,
                                                    k_s,
                                                    FontId::proportional(12.0),
                                                    c.text_2,
                                                );
                                                ui.painter().text(
                                                    Pos2::new(rr.max.x, rr.center().y),
                                                    egui::Align2::RIGHT_CENTER,
                                                    v_s,
                                                    FontId::proportional(12.0),
                                                    c.text,
                                                );
                                                ui.painter().hline(
                                                    rr.x_range(),
                                                    rr.max.y,
                                                    Stroke::new(1.0_f32, c.border),
                                                );
                                            }
                                        },
                                    );
                                });

                                ui.add_space(26.0);
                                ui.label(RichText::new("Events").size(11.5).color(c.text_3));
                                ui.add_space(6.0);

                                for (ev_i, (ev_sec, ev_ts_str, ev_kind, ev_det)) in
                                    ins.event_rows.iter().enumerate()
                                {
                                    let (er, e_resp) = ui.allocate_exact_size(
                                        Vec2::new(right_w, 32.0),
                                        Sense::click(),
                                    );
                                    if e_resp.hovered() {
                                        ctx.set_cursor_icon(CursorIcon::PointingHand);
                                        ui.painter().rect_filled(
                                            er,
                                            CornerRadius::same(2),
                                            c.surface_2,
                                        );
                                    }
                                    ui.painter().text(
                                        Pos2::new(er.min.x, er.center().y),
                                        egui::Align2::LEFT_CENTER,
                                        ev_ts_str,
                                        FontId::monospace(11.5),
                                        c.text_3,
                                    );
                                    ui.painter().text(
                                        Pos2::new(er.min.x + 56.0, er.center().y),
                                        egui::Align2::LEFT_CENTER,
                                        ev_kind,
                                        FontId::proportional(12.0),
                                        c.text,
                                    );
                                    ui.painter().text(
                                        Pos2::new(er.min.x + 170.0, er.center().y),
                                        egui::Align2::LEFT_CENTER,
                                        ev_det,
                                        FontId::proportional(12.0),
                                        c.text_2,
                                    );
                                    ui.painter().hline(
                                        er.x_range(),
                                        er.max.y,
                                        Stroke::new(1.0_f32, c.border),
                                    );
                                    let _ = ev_i;
                                    if e_resp.clicked() {
                                        ed.playhead_secs = (*ev_sec).clamp(0.0, dur);
                                        let target_ms =
                                            (ed.playhead_secs * 1000.0).round() as u64;
                                        ed.pending_preview_ms = Some((target_ms, Instant::now()));
                                        if let Some(ref tx) = worker_tx {
                                            let _ = tx.send(PreviewWorkerCmd::SeekAudio {
                                                target_ms,
                                            });
                                        }
                                    }
                                }
                            },
                        );
                    });
                });

            if switch_to_editor {
                if let Some(ref mut ed) = self.editor_state {
                    ed.inspect_mode = false;
                }
            }
            if toggle_fav_clicked {
                self.toggle_clip_favorite(clip.id);
            }
            if share_clip_clicked {
                match self.bridge.copy_file_to_clipboard(&clip.file_path) {
                    Ok(()) => self.show_toast(super::clips_page::copy_clip_toast(), None),
                    Err(e) => self.show_toast(format!("Couldn't copy clip ({e}). Try again or open the folder."), None),
                }
            }
            if close_editor {
                self.close_editor_session();
                self.view = ViewTab::Clips;
            }
            return;
        }

        let card_border = c.border;
        let stage_black = c.stage_bg;
        let ctrl_bg = c.surface_2;
        let ctrl_border = c.border_strong;
        let text_main = c.text;
        let text_sub = c.text_2;
        let text_muted = c.text_3;
        let accent_blue = c.accent;

        let mut audio_mix_updated: Option<AudioStemMixConfig> = None;

        ScrollArea::vertical()
            .id_salt("clotch_cinema_editor_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let Some(ref mut ed) = self.editor_state else {
                    return;
                };

                let top_w = ui.available_width().max(640.0);
                let (top_rect, _) = ui.allocate_exact_size(Vec2::new(top_w, 28.0), Sense::hover());
                let mut left_top_ui = ui.new_child(
                    UiBuilder::new()
                        .max_rect(Rect::from_min_max(
                            top_rect.min,
                            Pos2::new(top_rect.min.x + 220.0, top_rect.max.y),
                        ))
                        .layout(Layout::left_to_right(Align::Center)),
                );
                if text_action_link(&mut left_top_ui, "< Clip details", text_sub, text_main)
                    .clicked()
                {
                    switch_to_inspect = true;
                }
                left_top_ui.add_space(12.0);
                if text_action_link(&mut left_top_ui, "All clips", text_muted, text_main).clicked()
                {
                    close_editor = true;
                }

                if ed.cached_title_id != clip.id || ed.cached_title.is_empty() {
                    ed.cached_title_id = clip.id;
                    ed.cached_title =
                        crate::gui::components::shape_arabic_for_egui(&clip.display_title);
                }
                ui.painter().text(
                    top_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    &ed.cached_title,
                    FontId::proportional(14.0),
                    text_main,
                );

                let mut right_top_ui = ui.new_child(
                    UiBuilder::new()
                        .max_rect(Rect::from_min_max(
                            Pos2::new(top_rect.max.x - 120.0, top_rect.min.y),
                            top_rect.max,
                        ))
                        .layout(Layout::right_to_left(Align::Center)),
                );
                let menu_id = right_top_ui.make_persistent_id("editor_top_more_menu");
                let more_btn = right_top_ui.add_sized(
                    Vec2::new(28.0, 26.0),
                    egui::Button::new(RichText::new("...").size(13.0).color(text_sub))
                        .fill(c.surface)
                        .stroke(Stroke::new(1.0_f32, card_border))
                        .rounding(CornerRadius::same(2)),
                );
                if more_btn.clicked() {
                    right_top_ui.memory_mut(|m| m.toggle_popup(menu_id));
                }
                egui::popup::popup_below_widget(
                    &right_top_ui,
                    menu_id,
                    &more_btn,
                    egui::popup::PopupCloseBehavior::CloseOnClickOutside,
                    |ui| {
                        ui.set_min_width(185.0);
                        if ui.button("Show in folder").clicked() {
                            open_in_folder = Some(clip.file_path.clone());
                            ui.memory_mut(|m| m.close_popup());
                        }
                        if clip.has_separate_stems
                            && ui.button("Export audio tracks").clicked()
                        {
                            export_stems_path = Some(clip.file_path.clone());
                            ui.memory_mut(|m| m.close_popup());
                        }
                        let cut_lbl = match ed.cut_mode {
                            CutMode::FrameExact => "Exact cut (switch to fast)",
                            _ => "Fast cut (switch to exact)",
                        };
                        if ui.button(cut_lbl).clicked() {
                            ed.cut_mode = match ed.cut_mode {
                                CutMode::FrameExact => CutMode::FastKeyframeCopy,
                                _ => CutMode::FrameExact,
                            };
                            ed.persist_project_state();
                            ui.memory_mut(|m| m.close_popup());
                        }
                        if ui.button("Reset all edits").clicked() {
                            ed.reset_project_edits(dur);
                            audio_mix_updated =
                                Some(ed.build_audio_mix_config(clip.has_separate_stems));
                            ui.memory_mut(|m| m.close_popup());
                        }
                    },
                );

                ui.add_space(12.0);

                let total_w = ui.available_width().max(680.0);
                let col_gap = 28.0;
                let right_col_w = 276.0f32.min(total_w * 0.34).max(230.0);
                let left_col_w = (total_w - right_col_w - col_gap).max(360.0);

                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = col_gap;

                    ui.allocate_ui_with_layout(
                        Vec2::new(left_col_w, 0.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            let stage_h = if ed.fullscreen_preview {
                                (ui.ctx().screen_rect().height() - 210.0).clamp(320.0, 760.0)
                            } else {
                                (left_col_w * 9.0 / 16.0).clamp(240.0, 560.0)
                            };
                            let (stage_rect, stage_resp) = ui.allocate_exact_size(
                                Vec2::new(left_col_w, stage_h),
                                Sense::click(),
                            );
                            ui.painter()
                                .rect_filled(stage_rect, CornerRadius::ZERO, stage_black);

                            let src_ar = if ed.source_width > 0
                                && ed.source_height > 0
                                && (ed.source_width != 1920 || ed.source_height != 1080)
                            {
                                (ed.source_width as f32 / ed.source_height as f32).clamp(0.2, 5.0)
                            } else if let Some((_, tex)) = ed.preview_texture.as_ref() {
                                let [tw, th] = tex.size();
                                ((tw.max(1) as f32) / (th.max(1) as f32)).clamp(0.2, 5.0)
                            } else if let Some(tex) = self.thumb_cache.get(clip.id) {
                                let [tw, th] = tex.size();
                                ((tw.max(1) as f32) / (th.max(1) as f32)).clamp(0.2, 5.0)
                            } else {
                                (ed.source_width.max(1) as f32 / ed.source_height.max(1) as f32)
                                    .clamp(0.2, 5.0)
                            };
                            let pad = 0.0f32;
                            let avail_w = (stage_rect.width() - pad * 2.0).max(120.0);
                            let avail_h = (stage_rect.height() - pad * 2.0).max(90.0);
                            let (vid_w, vid_h) = if avail_w / avail_h > src_ar {
                                (avail_h * src_ar, avail_h)
                            } else {
                                (avail_w, avail_w / src_ar)
                            };
                            let vid_rect = Rect::from_center_size(
                                stage_rect.center(),
                                Vec2::new(vid_w, vid_h),
                            );
                            ed.update_vp_from_rect(
                                vid_rect.width(),
                                vid_rect.height(),
                                ctx.pixels_per_point(),
                            );

                            let preview_tex_id = ed
                                .preview_texture
                                .as_ref()
                                .map(|(_, tex)| tex.id())
                                .or_else(|| self.thumb_cache.get(clip.id).map(|tex| tex.id()));

                            if let Some(tid) = preview_tex_id {
                                ui.painter().image(
                                    tid,
                                    vid_rect,
                                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                    c.stage_handle,
                                );
                            }

                            if ed.crop_preset != CropPresetMode::None {
                                let cr = ed.crop_rect.sanitized();
                                let crop_screen = Rect::from_min_max(
                                    Pos2::new(
                                        vid_rect.left() + cr.x * vid_rect.width(),
                                        vid_rect.top() + cr.y * vid_rect.height(),
                                    ),
                                    Pos2::new(
                                        vid_rect.left() + (cr.x + cr.w) * vid_rect.width(),
                                        vid_rect.top() + (cr.y + cr.h) * vid_rect.height(),
                                    ),
                                );
                                let dim_col = c.stage_overlay;
                                if crop_screen.top() > vid_rect.top() {
                                    ui.painter().rect_filled(
                                        Rect::from_min_max(
                                            vid_rect.min,
                                            Pos2::new(vid_rect.right(), crop_screen.top()),
                                        ),
                                        CornerRadius::ZERO,
                                        dim_col,
                                    );
                                }
                                if crop_screen.bottom() < vid_rect.bottom() {
                                    ui.painter().rect_filled(
                                        Rect::from_min_max(
                                            Pos2::new(vid_rect.left(), crop_screen.bottom()),
                                            vid_rect.max,
                                        ),
                                        CornerRadius::ZERO,
                                        dim_col,
                                    );
                                }
                                if crop_screen.left() > vid_rect.left() {
                                    ui.painter().rect_filled(
                                        Rect::from_min_max(
                                            Pos2::new(vid_rect.left(), crop_screen.top()),
                                            Pos2::new(crop_screen.left(), crop_screen.bottom()),
                                        ),
                                        CornerRadius::ZERO,
                                        dim_col,
                                    );
                                }
                                if crop_screen.right() < vid_rect.right() {
                                    ui.painter().rect_filled(
                                        Rect::from_min_max(
                                            Pos2::new(crop_screen.right(), crop_screen.top()),
                                            Pos2::new(vid_rect.right(), crop_screen.bottom()),
                                        ),
                                        CornerRadius::ZERO,
                                        dim_col,
                                    );
                                }
                                ui.painter().rect_stroke(
                                    crop_screen,
                                    CornerRadius::same(2),
                                    Stroke::new(1.5_f32, accent_blue), egui::StrokeKind::Middle,);

                                let crop_inter = ui.interact(
                                    vid_rect.expand(10.0),
                                    ui.make_persistent_id("editor_crop_stage_interact"),
                                    Sense::click_and_drag(),
                                );
                                let handle_hit = 12.0;
                                if crop_inter.drag_started() {
                                    if let Some(pos) = crop_inter.interact_pointer_pos() {
                                        let near_tl =
                                            pos.distance(crop_screen.left_top()) <= handle_hit;
                                        let near_tr =
                                            pos.distance(crop_screen.right_top()) <= handle_hit;
                                        let near_bl =
                                            pos.distance(crop_screen.left_bottom()) <= handle_hit;
                                        let near_br =
                                            pos.distance(crop_screen.right_bottom()) <= handle_hit;
                                        ed.dragging_crop_handle = if near_tl {
                                            Some("tl")
                                        } else if near_tr {
                                            Some("tr")
                                        } else if near_bl {
                                            Some("bl")
                                        } else if near_br {
                                            Some("br")
                                        } else if crop_screen.contains(pos) {
                                            Some("move")
                                        } else {
                                            None
                                        };
                                        ed.crop_drag_origin =
                                            Some((pos.x, pos.y, ed.crop_rect.sanitized()));
                                    }
                                }
                                if crop_inter.dragged() {
                                    if let (Some(pos), Some((ox, oy, orig))) =
                                        (crop_inter.interact_pointer_pos(), ed.crop_drag_origin)
                                    {
                                        let dx = (pos.x - ox) / vid_rect.width().max(1.0);
                                        let dy = (pos.y - oy) / vid_rect.height().max(1.0);
                                        let locked_ratio = ed
                                            .crop_preset
                                            .aspect_ratio()
                                            .map(|target_ar| target_ar / src_ar);
                                        let mut next = orig;
                                        match ed.dragging_crop_handle {
                                            Some("move") => {
                                                next.x = (orig.x + dx)
                                                    .clamp(0.0, (1.0 - orig.w).max(0.0));
                                                next.y = (orig.y + dy)
                                                    .clamp(0.0, (1.0 - orig.h).max(0.0));
                                            }
                                            Some(corner) => {
                                                if let Some(r_norm) = locked_ratio {
                                                    let new_w = if corner.ends_with('r') {
                                                        (orig.w + dx)
                                                            .clamp(0.1, 1.0 - orig.x)
                                                            .min((1.0 - orig.y) * r_norm)
                                                    } else {
                                                        let right = orig.x + orig.w;
                                                        let w = (orig.w - dx)
                                                            .clamp(0.1, right)
                                                            .min((1.0 - orig.y) * r_norm);
                                                        next.x = (right - w).max(0.0);
                                                        w
                                                    };
                                                    let new_h =
                                                        (new_w / r_norm).clamp(0.1, 1.0 - orig.y);
                                                    next.w = (new_h * r_norm)
                                                        .clamp(0.1, 1.0 - next.x);
                                                    next.h = new_h;
                                                } else {
                                                    if corner.contains('l') {
                                                        let right = orig.x + orig.w;
                                                        let nx = (orig.x + dx)
                                                            .clamp(0.0, (right - 0.1).max(0.0));
                                                        next.x = nx;
                                                        next.w = (right - nx).max(0.1);
                                                    } else if corner.contains('r') {
                                                        next.w = (orig.w + dx)
                                                            .clamp(0.1, (1.0 - orig.x).max(0.1));
                                                    }
                                                    if corner.contains('t') {
                                                        let bottom = orig.y + orig.h;
                                                        let ny = (orig.y + dy)
                                                            .clamp(0.0, (bottom - 0.1).max(0.0));
                                                        next.y = ny;
                                                        next.h = (bottom - ny).max(0.1);
                                                    } else if corner.contains('b') {
                                                        next.h = (orig.h + dy)
                                                            .clamp(0.1, (1.0 - orig.y).max(0.1));
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                        ed.crop_rect = next.sanitized();
                                    }
                                }
                                if crop_inter.drag_stopped() {
                                    ed.dragging_crop_handle = None;
                                    ed.crop_drag_origin = None;
                                }
                            } else if stage_resp.clicked() {
                                ed.is_playing = !ed.is_playing;
                                if ed.is_playing {
                                    ed.last_play_tick = Some(Instant::now());
                                } else {
                                    ed.last_play_tick = None;
                                }
                                push_play_state(ctx, ed, &worker_tx);
                            }

                            let prog_playhead =
                                ed.segment_model.source_to_program_secs(ed.playhead_secs);
                            let kept_dur = ed.total_kept_duration_secs(dur);
                            let disp_play = if !ed.deleted_segments.is_empty() {
                                prog_playhead
                            } else {
                                ed.playhead_secs
                            };
                            let disp_total = if !ed.deleted_segments.is_empty() {
                                kept_dur
                            } else {
                                dur
                            };
                            let stage_time_key = (
                                disp_play.max(0.0).round() as u64,
                                disp_total.max(0.0).round() as u64,
                            );
                            if ed.cached_stage_time_key != stage_time_key {
                                ed.cached_stage_time_key = stage_time_key;
                                ed.cached_stage_time_text = format!(
                                    "{} / {}",
                                    format_mm_ss(disp_play),
                                    format_mm_ss(disp_total)
                                );
                            }
                            ui.painter().text(
                                Pos2::new(stage_rect.left() + 14.0, stage_rect.bottom() - 12.0),
                                egui::Align2::LEFT_BOTTOM,
                                &ed.cached_stage_time_text,
                                FontId::monospace(12.0),
                                text_main,
                            );

                            ui.painter().rect_stroke(
                                stage_rect,
                                CornerRadius::ZERO,
                                Stroke::new(1.0_f32, card_border), egui::StrokeKind::Middle,);

                            ui.add_space(12.0);

                            let tl_w = left_col_w;
                            let ripple_active = !ed.deleted_segments.is_empty()
                                && ed.segment_model.has_kept_segments();
                            let prog_dur = ed.segment_model.program_duration_secs().max(0.1);
                            let effective_dur = if ripple_active { prog_dur } else { dur };
                            let (raw_vs, raw_ve) = ed.visible_window(dur);
                            let (view_start, view_end) = if ripple_active {
                                let scale = (prog_dur / dur.max(0.1)).clamp(0.01, 1.0);
                                (raw_vs * scale, (raw_ve * scale).max(raw_vs * scale + 0.05))
                            } else {
                                (raw_vs, raw_ve)
                            };
                            let view_span = (view_end - view_start).max(0.05);
                            let time_to_x = |t_sec: f64, rect: Rect| -> f32 {
                                let norm =
                                    ((t_sec - view_start) / view_span).clamp(0.0, 1.0) as f32;
                                rect.left() + norm * rect.width()
                            };
                            let x_to_time = |x_px: f32, rect: Rect| -> f64 {
                                let norm = ((x_px - rect.left()) / rect.width().max(1.0))
                                    .clamp(0.0, 1.0)
                                    as f64;
                                (view_start + norm * view_span).clamp(0.0, effective_dur)
                            };

                            let tl_h = 46.0;
                            let (tl_rect, tl_resp) = ui.allocate_exact_size(
                                Vec2::new(tl_w, tl_h),
                                Sense::click_and_drag(),
                            );

                            if tl_resp.hovered() {
                                let (wheel_y, wheel_x, ctrl_down) = ctx.input(|i| {
                                    (
                                        i.smooth_scroll_delta.y,
                                        i.smooth_scroll_delta.x,
                                        i.modifiers.ctrl || i.modifiers.command,
                                    )
                                });
                                if ctrl_down && wheel_y.abs() > 0.5 {
                                    let anchor_disp = tl_resp
                                        .hover_pos()
                                        .map(|p| x_to_time(p.x, tl_rect))
                                        .unwrap_or_else(|| {
                                            if ripple_active {
                                                ed.segment_model
                                                    .source_to_program_secs(ed.playhead_secs)
                                            } else {
                                                ed.playhead_secs
                                            }
                                        });
                                    let anchor_src = if ripple_active {
                                        ed.segment_model.program_to_source_secs(anchor_disp)
                                    } else {
                                        anchor_disp
                                    };
                                    let factor = if wheel_y > 0.0 { 1.18 } else { 1.0 / 1.18 };
                                    ed.zoom_around(anchor_src, factor, dur);
                                } else if wheel_x.abs() > 0.5
                                    || (!ctrl_down && wheel_y.abs() > 0.5 && ed.zoom_factor > 1.01)
                                {
                                    let delta_px =
                                        if wheel_x.abs() > 0.5 { -wheel_x } else { -wheel_y };
                                    let delta_sec =
                                        (delta_px as f64 / tl_rect.width().max(1.0) as f64)
                                            * (raw_ve - raw_vs).max(0.05);
                                    ed.pan_by_secs(delta_sec, dur);
                                }
                            }

                            ui.painter()
                                .rect_filled(tl_rect, CornerRadius::ZERO, c.surface);

                            let prog_segs = ed.segment_model.program_segments();
                            let hot_piece = ed.piece_here(dur);
                            let fallback_tid = self.thumb_cache.get(clip.id).map(|t| t.id());
                            let rect_key = (tl_rect.min.x.to_bits() as u64)
                                | ((tl_rect.min.y.to_bits() as u64) << 32);
                            let size_key = (tl_rect.width().to_bits() as u64)
                                | ((tl_rect.height().to_bits() as u64) << 32);
                            let mut seg_sig: u64 = 0;
                            for (i, (sidx, ps, pe, ss, es)) in prog_segs.iter().enumerate() {
                                seg_sig = seg_sig.rotate_left(7)
                                    ^ (i as u64)
                                    ^ ((*sidx as u64) << 8)
                                    ^ ps.to_bits()
                                    ^ pe.to_bits().rotate_left(11)
                                    ^ ss.to_bits().rotate_left(19)
                                    ^ es.to_bits().rotate_left(29);
                            }
                            let mut slot_mask: usize = (ripple_active as usize)
                                | ((fallback_tid.is_some() as usize) << 1)
                                | (prog_segs.len() << 16);
                            for (si, sl) in ed.filmstrip_slots.iter().enumerate() {
                                if sl.is_some() && si < 14 {
                                    slot_mask |= 1 << (si + 2);
                                }
                            }
                            let tl_key = (
                                rect_key,
                                size_key,
                                view_start.to_bits(),
                                view_end.to_bits(),
                                seg_sig,
                                slot_mask,
                            );
                            if ed.cached_tl_key != tl_key {
                                ed.cached_tl_key = tl_key;
                                ed.cached_tl_segs.clear();
                                let gap_half_px = if prog_segs.len() > 1 { 2.0f32 } else { 0.0f32 };
                                let strip_ar = (ed.source_width.max(1) as f32
                                    / ed.source_height.max(1) as f32)
                                    .clamp(0.4, 3.0);
                                for (order_i, (seg_idx, p_start, p_end, s_sec, e_sec)) in
                                    prog_segs.iter().enumerate()
                                {
                                    let disp_s = if ripple_active { *p_start } else { *s_sec };
                                    let disp_e = if ripple_active { *p_end } else { *e_sec };
                                    if disp_e < view_start || disp_s > view_end {
                                        continue;
                                    }
                                    let raw_x0 = time_to_x(disp_s.max(view_start), tl_rect);
                                    let raw_x1 = time_to_x(disp_e.min(view_end), tl_rect);
                                    let sx0 = if order_i > 0 && disp_s >= view_start {
                                        (raw_x0 + gap_half_px).min(raw_x1)
                                    } else {
                                        raw_x0
                                    };
                                    let sx1 = if order_i + 1 < prog_segs.len() && disp_e <= view_end {
                                        (raw_x1 - gap_half_px).max(sx0)
                                    } else {
                                        raw_x1
                                    };
                                    let seg_rect = Rect::from_min_max(
                                        Pos2::new(sx0, tl_rect.top()),
                                        Pos2::new(sx1, tl_rect.bottom()),
                                    );
                                    let seg_w = seg_rect.width();
                                    let seg_h = seg_rect.height();
                                    let mut tiles = Vec::new();
                                    if seg_w > 4.0 && seg_h > 4.0 {
                                        let tile_w = (seg_h * strip_ar).max(28.0);
                                        let num_tiles = ((seg_w / tile_w).ceil() as usize).clamp(1, 28);
                                        let vis_s = if ripple_active {
                                            s_sec + (disp_s.max(view_start) - p_start)
                                        } else {
                                            disp_s.max(view_start)
                                        };
                                        let vis_e = if ripple_active {
                                            s_sec + (disp_e.min(view_end) - p_start)
                                        } else {
                                            disp_e.min(view_end)
                                        };
                                        let vis_span = (vis_e - vis_s).max(0.01);
                                        for ti in 0..num_tiles {
                                            let tx0 = seg_rect.min.x + (ti as f32) * tile_w;
                                            if tx0 >= seg_rect.max.x {
                                                break;
                                            }
                                            let tx1 = (tx0 + tile_w).min(seg_rect.max.x);
                                            let tile_rect = Rect::from_min_max(
                                                Pos2::new(tx0, seg_rect.min.y),
                                                Pos2::new(tx1, seg_rect.max.y),
                                            );
                                            let frac = ((tx0 + tx1) * 0.5 - seg_rect.min.x) / seg_w.max(1.0);
                                            let sample_t = vis_s + (frac as f64) * vis_span;
                                            let chosen_tid = ed
                                                .filmstrip_slots
                                                .iter()
                                                .filter_map(|s| s.as_ref())
                                                .min_by(|a, b| {
                                                    (a.0 - sample_t)
                                                        .abs()
                                                        .partial_cmp(&(b.0 - sample_t).abs())
                                                        .unwrap_or(std::cmp::Ordering::Equal)
                                                })
                                                .map(|(_, tex)| tex.id())
                                                .or(fallback_tid);
                                            if let Some(tid) = chosen_tid {
                                                let u_max = ((tx1 - tx0) / tile_w).clamp(0.05, 1.0);
                                                tiles.push(CachedTlTile {
                                                    tex_id: tid,
                                                    rect: tile_rect,
                                                    u_max,
                                                    sep_x: if ti > 0 { Some(tx0) } else { None },
                                                });
                                            }
                                        }
                                    }
                                    ed.cached_tl_segs.push(CachedTlSeg {
                                        seg_idx: *seg_idx,
                                        rect: seg_rect,
                                        tiles,
                                    });
                                }
                            }
                            let seg_count = prog_segs.len();
                            for seg_cache in &ed.cached_tl_segs {
                                let seg_rect = seg_cache.rect;
                                ui.painter().rect_filled(
                                    seg_rect,
                                    CornerRadius::ZERO,
                                    Color32::from_rgb(24, 25, 29),
                                );
                                if !seg_cache.tiles.is_empty() {
                                    for tile in &seg_cache.tiles {
                                        ui.painter().image(
                                            tile.tex_id,
                                            tile.rect,
                                            Rect::from_min_max(
                                                Pos2::ZERO,
                                                Pos2::new(tile.u_max, 1.0),
                                            ),
                                            Color32::from_rgba_unmultiplied(210, 212, 218, 225),
                                        );
                                        if let Some(sx) = tile.sep_x {
                                            ui.painter().line_segment(
                                                [
                                                    Pos2::new(sx, seg_rect.min.y),
                                                    Pos2::new(sx, seg_rect.max.y),
                                                ],
                                                Stroke::new(
                                                    1.0_f32,
                                                    Color32::from_rgba_unmultiplied(10, 11, 14, 110),
                                                ),
                                            );
                                        }
                                    }
                                    ui.painter().rect_filled(
                                        seg_rect,
                                        CornerRadius::ZERO,
                                        Color32::from_rgba_unmultiplied(12, 13, 16, 48),
                                    );
                                }
                                let is_hot = hot_piece == Some(seg_cache.seg_idx) && seg_count > 1;
                                if is_hot {
                                    ui.painter().rect_filled(
                                        seg_rect,
                                        CornerRadius::ZERO,
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 26),
                                    );
                                    ui.painter().rect_stroke(
                                        seg_rect.shrink(0.5),
                                        CornerRadius::ZERO,
                                        Stroke::new(
                                            1.0_f32,
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 170),
                                        ), egui::StrokeKind::Middle,);
                                }
                            }

                            let trim_l_x = if ripple_active {
                                time_to_x(0.0, tl_rect)
                            } else {
                                time_to_x(ed.trim_start_secs, tl_rect)
                            };
                            let trim_r_x = if ripple_active {
                                time_to_x(prog_dur, tl_rect)
                            } else {
                                time_to_x(ed.trim_end_secs, tl_rect)
                            };

                            if !ripple_active && trim_l_x > tl_rect.left() {
                                ui.painter().rect_filled(
                                    Rect::from_min_max(
                                        tl_rect.min,
                                        Pos2::new(trim_l_x, tl_rect.bottom()),
                                    ),
                                    CornerRadius::ZERO,
                                    Color32::from_rgba_unmultiplied(8, 8, 10, 185),
                                );
                            }
                            if !ripple_active && trim_r_x < tl_rect.right() {
                                ui.painter().rect_filled(
                                    Rect::from_min_max(
                                        Pos2::new(trim_r_x, tl_rect.top()),
                                        tl_rect.max,
                                    ),
                                    CornerRadius::ZERO,
                                    Color32::from_rgba_unmultiplied(8, 8, 10, 185),
                                );
                            }

                            for ev in &clip.events {
                                let ev_src_s =
                                    (ev.offset_ms() as f64 / 1000.0).clamp(0.0, dur);
                                if ripple_active && ed.segment_model.is_deleted_at(ev_src_s) {
                                    continue;
                                }
                                let ev_disp_s = if ripple_active {
                                    ed.segment_model.source_to_program_secs(ev_src_s)
                                } else {
                                    ev_src_s
                                };
                                if ev_disp_s >= view_start && ev_disp_s <= view_end {
                                    let ex = time_to_x(ev_disp_s, tl_rect);
                                    ui.painter().vline(
                                        ex,
                                        tl_rect.y_range(),
                                        Stroke::new(1.5_f32, accent_blue),
                                    );
                                }
                            }

                            ui.painter().rect_stroke(
                                tl_rect,
                                CornerRadius::ZERO,
                                Stroke::new(1.0_f32, card_border), egui::StrokeKind::Middle,);

                            if (tl_resp.drag_started() || tl_resp.clicked()) && ed.is_playing {
                                ed.is_playing = false;
                                ed.last_play_tick = None;
                                let cur_ms = (ed.playhead_secs * 1000.0).round() as u64;
                                if let Some(ref tx) = worker_tx {
                                    let _ = tx.send(PreviewWorkerCmd::SetPlayState {
                                        is_playing: false,
                                        position_ms: Some(cur_ms),
                                    });
                                }
                            }
                            if tl_resp.drag_started() {
                                if tl_resp.interact_pointer_pos().is_some() {
                                    let shift_down = ctx.input(|i| i.modifiers.shift);
                                    if shift_down {
                                        ed.dragging_handle = Some("pan");
                                    } else {
                                        ed.dragging_handle = Some("playhead");
                                    }
                                }
                            }

                            if tl_resp.dragged() || tl_resp.clicked() {
                                if let Some(pos) = tl_resp.interact_pointer_pos() {
                                    let disp_sec = x_to_time(pos.x, tl_rect);
                                    let sec = if ripple_active {
                                        ed.segment_model.program_to_source_secs(disp_sec)
                                    } else {
                                        disp_sec
                                    };

                                    if tl_resp.clicked() && ed.dragging_handle.is_none() {
                                        ed.playhead_secs =
                                            sec.clamp(ed.trim_start_secs, ed.trim_end_secs);
                                        let clicked_seg = if ripple_active {
                                            ed.segment_model.program_segment_at(disp_sec)
                                        } else {
                                            prog_segs
                                                .iter()
                                                .find(|(_, _, _, s, e)| {
                                                    sec >= *s - 0.02 && sec <= *e + 0.02
                                                })
                                                .map(|(idx, _, _, _, _)| *idx)
                                        };
                                        ed.selected_segment_idx = clicked_seg;
                                        ed.segment_model.select(clicked_seg);
                                        let target_ms =
                                            (ed.playhead_secs * 1000.0).round() as u64;
                                        ed.pending_preview_ms =
                                            Some((target_ms, Instant::now()));
                                        if let Some(ref tx) = worker_tx {
                                            let _ = tx
                                                .send(PreviewWorkerCmd::SeekAudio { target_ms });
                                        }
                                    } else {
                                        match ed.dragging_handle {
                                            Some("pan") => {
                                                let dx = tl_resp.drag_delta().x;
                                                let dt = -(dx as f64
                                                    / tl_rect.width().max(1.0) as f64)
                                                    * (raw_ve - raw_vs).max(0.05);
                                                ed.pan_by_secs(dt, dur);
                                            }
                                            Some("start") => {
                                                let new_s = sec.clamp(
                                                    0.0_f64,
                                                    (ed.trim_end_secs - 0.5_f64).max(0.0_f64),
                                                );
                                                ed.set_trim_start(new_s, dur);
                                                if ed.playhead_secs < ed.trim_start_secs {
                                                    ed.playhead_secs = ed.trim_start_secs;
                                                }
                                                let target_ms =
                                                    (ed.playhead_secs * 1000.0).round() as u64;
                                                ed.pending_preview_ms =
                                                    Some((target_ms, Instant::now()));
                                            }
                                            Some("end") => {
                                                let new_e = sec.clamp(
                                                    (ed.trim_start_secs + 0.5_f64).min(dur),
                                                    dur,
                                                );
                                                ed.set_trim_end(new_e, dur);
                                                if ed.playhead_secs > ed.trim_end_secs {
                                                    ed.playhead_secs = ed.trim_end_secs;
                                                }
                                                let target_ms =
                                                    (ed.playhead_secs * 1000.0).round() as u64;
                                                ed.pending_preview_ms =
                                                    Some((target_ms, Instant::now()));
                                            }
                                            _ => {
                                                ed.playhead_secs = sec.clamp(
                                                    ed.trim_start_secs,
                                                    ed.trim_end_secs,
                                                );
                                                let sel_seg = if ripple_active {
                                                    ed.segment_model.program_segment_at(disp_sec)
                                                } else {
                                                    prog_segs
                                                        .iter()
                                                        .find(|(_, _, _, s, e)| {
                                                            ed.playhead_secs >= *s - 0.02
                                                                && ed.playhead_secs <= *e + 0.02
                                                        })
                                                        .map(|(idx, _, _, _, _)| *idx)
                                                };
                                                ed.selected_segment_idx = sel_seg;
                                                ed.segment_model.select(sel_seg);
                                                let target_ms =
                                                    (ed.playhead_secs * 1000.0).round() as u64;
                                                ed.pending_preview_ms =
                                                    Some((target_ms, Instant::now()));
                                                if let Some(ref tx) = worker_tx {
                                                    let _ = tx.send(PreviewWorkerCmd::SeekAudio {
                                                        target_ms,
                                                    });
                                                }
                                            }
                                        }
                                    }
                                }
                            }

                            if tl_resp.drag_stopped() {
                                if matches!(ed.dragging_handle, Some("start") | Some("end")) {
                                    ed.persist_project_state();
                                }
                                ed.dragging_handle = None;
                            }

                            let play_disp_sec = if ripple_active {
                                ed.segment_model.source_to_program_secs(ed.playhead_secs)
                            } else {
                                ed.playhead_secs
                            };
                            let play_x = time_to_x(play_disp_sec, tl_rect);
                            ui.painter().vline(
                                play_x,
                                (tl_rect.top() - 4.0)..=(tl_rect.bottom() + 4.0),
                                Stroke::new(2.0_f32, Color32::WHITE),
                            );

                            ui.add_space(8.0);
                            let (lbl_rect, _) =
                                ui.allocate_exact_size(Vec2::new(tl_w, 18.0), Sense::hover());
                            let trim_key = (
                                ed.trim_start_secs.max(0.0).round() as u64,
                                kept_dur.max(0.0).round() as u64,
                                ed.trim_end_secs.max(0.0).round() as u64,
                            );
                            if ed.cached_trim_labels_key != trim_key {
                                ed.cached_trim_labels_key = trim_key;
                                ed.cached_trim_labels = [
                                    format!("Start {}", format_mm_ss(ed.trim_start_secs)),
                                    format!("Length {}", format_mm_ss(kept_dur)),
                                    format!("End {}", format_mm_ss(ed.trim_end_secs)),
                                ];
                            }
                            ui.painter().text(
                                Pos2::new(lbl_rect.min.x, lbl_rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                &ed.cached_trim_labels[0],
                                FontId::proportional(11.5),
                                text_muted,
                            );
                            ui.painter().text(
                                lbl_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                &ed.cached_trim_labels[1],
                                FontId::proportional(11.5),
                                text_muted,
                            );
                            ui.painter().text(
                                Pos2::new(lbl_rect.max.x, lbl_rect.center().y),
                                egui::Align2::RIGHT_CENTER,
                                &ed.cached_trim_labels[2],
                                FontId::proportional(11.5),
                                text_muted,
                            );

                            ui.add_space(12.0);

                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 18.0;
                                let play_txt = if ed.is_playing { "Pause" } else { "Play" };
                                if text_action_link(ui, play_txt, text_main, accent_blue).clicked()
                                {
                                    ed.is_playing = !ed.is_playing;
                                    if ed.is_playing {
                                        let kept = ed.kept_segments_ms(dur);
                                        let first_start = kept
                                            .first()
                                            .map(|&(s, _)| s as f64 / 1000.0)
                                            .unwrap_or(ed.trim_start_secs);
                                        let last_end = kept
                                            .last()
                                            .map(|&(_, e)| e as f64 / 1000.0)
                                            .unwrap_or(ed.trim_end_secs);
                                        if ed.playhead_secs >= last_end - 0.05
                                            || ed.playhead_secs < first_start
                                        {
                                            ed.playhead_secs = first_start;
                                            ed.last_preview_req_ms = None;
                                        }
                                        ed.last_play_tick = Some(Instant::now());
                                    } else {
                                        ed.last_play_tick = None;
                                    }
                                    push_play_state(ctx, ed, &worker_tx);
                                }

                                let chop_btn = ui.add_sized(
                                    Vec2::new(86.0, 26.0),
                                    egui::Button::new(
                                        RichText::new("Split  S").size(12.0).color(text_main),
                                    )
                                    .fill(c.surface_2)
                                    .stroke(Stroke::new(1.0_f32, card_border))
                                    .rounding(CornerRadius::same(2)),
                                );
                                if chop_btn.clicked() {
                                    if ed.is_playing {
                                        ed.is_playing = false;
                                        ed.last_play_tick = None;
                                        let cur_ms = (ed.playhead_secs * 1000.0).round() as u64;
                                        if let Some(ref tx) = worker_tx {
                                            let _ = tx.send(PreviewWorkerCmd::SetPlayState {
                                                is_playing: false,
                                                position_ms: Some(cur_ms),
                                            });
                                        }
                                    }
                                    if ed.chop_here(dur) {
                                        ed.persist_project_state();
                                    }
                                }

                                let can_yeet = ed
                                    .compute_segments(dur)
                                    .iter()
                                    .filter(|(_, _, _, d)| !*d)
                                    .count()
                                    > 1;
                                let yeet_btn = ui.add_enabled(
                                    can_yeet,
                                    egui::Button::new(
                                        RichText::new("Delete  Del").size(12.0).color(text_main),
                                    )
                                    .fill(c.surface_2)
                                    .stroke(Stroke::new(1.0_f32, card_border))
                                    .rounding(CornerRadius::same(2))
                                    .min_size(Vec2::new(96.0, 26.0)),
                                );
                                if yeet_btn.clicked() && ed.yeet_piece(dur) {
                                    let target_ms = (ed.playhead_secs * 1000.0).round() as u64;
                                    ed.pending_preview_ms = Some((target_ms, Instant::now()));
                                    if let Some(ref tx) = worker_tx {
                                        let _ = tx.try_send(PreviewWorkerCmd::SeekAudio {
                                            target_ms,
                                        });
                                    }
                                    ed.persist_project_state();
                                }

                                let jump_lbl = if crate::gui::pages::clips_page::is_sports_game_name(&clip.game) {
                                    "Next goal"
                                } else {
                                    "Next kill"
                                };
                                if text_action_link(ui, jump_lbl, text_sub, text_main).clicked() {
                                    let mut ev_times: Vec<f64> = clip
                                        .events
                                        .iter()
                                        .map(|e| (e.offset_ms() as f64 / 1000.0).clamp(0.0, dur))
                                        .collect();
                                    ev_times.sort_by(|a, b| {
                                        a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
                                    });
                                    if let Some(&next_t) = ev_times
                                        .iter()
                                        .find(|&&t| t > ed.playhead_secs + 0.15)
                                        .or_else(|| ev_times.first())
                                    {
                                        ed.playhead_secs = next_t;
                                        let target_ms = (next_t * 1000.0).round() as u64;
                                        ed.pending_preview_ms = Some((target_ms, Instant::now()));
                                        if let Some(ref tx) = worker_tx {
                                            let _ = tx.send(PreviewWorkerCmd::SeekAudio {
                                                target_ms,
                                            });
                                        }
                                    }
                                }

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.spacing_mut().item_spacing.x = 14.0;
                                    if !ed.segment_model.redo_stack.is_empty()
                                        && text_action_link(ui, "Redo", text_sub, text_main)
                                            .clicked()
                                        && ed.redo_segment_edit()
                                    {
                                        ed.persist_project_state();
                                    }
                                    if !ed.segment_model.undo_stack.is_empty()
                                        && text_action_link(ui, "Undo", text_sub, text_main)
                                            .clicked()
                                        && ed.undo_segment_edit()
                                    {
                                        ed.persist_project_state();
                                    }

                                });
                            });
                        },
                    );

                    ui.allocate_ui_with_layout(
                        Vec2::new(right_col_w, 0.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_max_width(right_col_w);
                            ui.label(RichText::new("Export as").size(11.5).color(text_muted));
                            ui.add_space(6.0);

                            let src_mb = if ed.file_size_mb > 0.0 {
                                ed.file_size_mb
                            } else {
                                24.0
                            };
                            let kept_ratio =
                                (ed.total_kept_duration_secs(dur) / dur.max(0.1)).clamp(0.1, 1.0);
                            let est_orig_mb = (src_mb * kept_ratio).round().max(1.0) as u32;
                            if ed.cached_est_mb_key != (clip.id, est_orig_mb)
                                || ed.cached_est_mb.is_empty()
                            {
                                ed.cached_est_mb_key = (clip.id, est_orig_mb);
                                ed.cached_est_mb = format!("~{est_orig_mb} MB");
                            }

                            let is_orig_active = ed.quality != "Discord 8 MB"
                                && ed.quality != "Discord 10 MB"
                                && ed.quality != "Small file"
                                && ed.quality != "Medium";
                            let is_discord8_active =
                                ed.quality == "Discord 8 MB" || ed.quality == "Small file";
                            let is_discord10_active = ed.quality == "Discord 10 MB";

                            let export_targets = [
                                (
                                    "orig",
                                    "Original quality",
                                    ed.cached_est_mb.as_str(),
                                    is_orig_active,
                                ),
                                (
                                    "discord8",
                                    "Discord 8 MB",
                                    "<= 8 MB",
                                    is_discord8_active,
                                ),
                                (
                                    "discord10",
                                    "Discord 10 MB",
                                    "<= 10 MB",
                                    is_discord10_active,
                                ),
                            ];

                            for (p_key, p_title, p_right, p_active) in export_targets {
                                let (p_rect, p_resp) = ui.allocate_exact_size(
                                    Vec2::new(right_col_w, 32.0),
                                    Sense::click(),
                                );
                                if p_resp.hovered() {
                                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                                }
                                if p_active {
                                    ui.painter().rect_filled(
                                        p_rect,
                                        CornerRadius::same(2),
                                        c.accent_soft,
                                    );
                                } else if p_resp.hovered() {
                                    ui.painter().rect_filled(
                                        p_rect,
                                        CornerRadius::same(2),
                                        c.surface_2,
                                    );
                                }
                                ui.painter().text(
                                    Pos2::new(p_rect.min.x + 10.0, p_rect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    p_title,
                                    FontId::proportional(12.0),
                                    text_main,
                                );
                                ui.painter().text(
                                    Pos2::new(p_rect.max.x - 10.0, p_rect.center().y),
                                    egui::Align2::RIGHT_CENTER,
                                    p_right,
                                    FontId::proportional(11.5),
                                    if p_active { text_sub } else { text_muted },
                                );
                                if p_resp.clicked() {
                                    match p_key {
                                        "orig" => {
                                            ed.quality = "High".to_string();
                                        }
                                        "discord8" => {
                                            ed.quality = "Discord 8 MB".to_string();
                                        }
                                        "discord10" => {
                                            ed.quality = "Discord 10 MB".to_string();
                                        }
                                        _ => {}
                                    }
                                    ed.persist_project_state();
                                }
                            }

                            ui.add_space(10.0);
                            ui.label(RichText::new("Crop").size(11.5).color(text_muted));
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                let crop_options = [
                                    (CropPresetMode::None, "Original"),
                                    (CropPresetMode::Vertical9x16, "9:16 TikTok"),
                                    (CropPresetMode::Square1x1, "1:1"),
                                    (CropPresetMode::Social4x5, "IG 4:5"),
                                    (CropPresetMode::Landscape16x9, "16:9"),
                                    (CropPresetMode::CustomFree, "Free crop"),
                                ];
                                for (cmode, clbl) in crop_options {
                                    let active = ed.crop_preset == cmode;
                                    if draw_mini_pill(ui, clbl, active, c).clicked() {
                                        ed.crop_preset = cmode;
                                        ed.crop_rect = cmode.default_rect_for_source(
                                            ed.source_width,
                                            ed.source_height,
                                        );
                                        ed.persist_project_state();
                                    }
                                }
                            });

                            ui.add_space(20.0);
                            ui.label(RichText::new("Audio").size(11.5).color(text_muted));
                            if ed.unseparated_audio || ed.unseparated_reason.is_some() {
                                ui.add_space(4.0);
                                if ed.cached_warn_key != ed.unseparated_reason
                                    || ed.cached_warn_text.is_empty()
                                {
                                    ed.cached_warn_key = ed.unseparated_reason.clone();
                                    let warn_msg = ed
                                        .unseparated_reason
                                        .as_deref()
                                        .unwrap_or("using combined audio");
                                    ed.cached_warn_text =
                                        format!("Single audio track, {warn_msg}");
                                }
                                ui.label(
                                    RichText::new(&ed.cached_warn_text)
                                        .size(10.5)
                                        .color(c.warning),
                                );
                            }
                            ui.add_space(6.0);

                            for st in &ed.stems {
                                if let Some(ref icon_p) = st.icon_path {
                                    if !ed.stem_icon_textures.contains_key(&st.id)
                                        && ed.stem_icon_attempted.insert(st.id.clone())
                                    {
                                        if let Ok(bytes) = std::fs::read(icon_p) {
                                            if let Ok(img) = image::load_from_memory(&bytes) {
                                                let rgba = img.to_rgba8();
                                                let (iw, ih) = rgba.dimensions();
                                                if iw > 0 && ih > 0 {
                                                    let ci = ColorImage::from_rgba_unmultiplied(
                                                        [iw as usize, ih as usize],
                                                        rgba.as_raw(),
                                                    );
                                                    let tex = ctx.load_texture(
                                                        format!("stem_icon_{}", st.id),
                                                        ci,
                                                        TextureOptions::LINEAR,
                                                    );
                                                    ed.stem_icon_textures.insert(st.id.clone(), tex);
                                                }
                                            }
                                        }
                                    }
                                }
                            }

                            let any_solo = ed.stems.iter().any(|s| s.solo);
                            let global_muted = ed.remove_all_audio;
                            let has_multiple_stems = ed.stems.len() > 1;
                            let mut clicked_stem_for_waveform: Option<String> = None;

                            for st in ed.stems.iter_mut() {
                                let icon_tex = ed.stem_icon_textures.get(&st.id);
                                let is_sel_wf =
                                    ed.selected_stem_id.as_deref() == Some(st.id.as_str());
                                let (changed, lbl_clicked) = Self::render_cinema_audio_slider_row(
                                    ui,
                                    st,
                                    icon_tex,
                                    is_sel_wf,
                                    any_solo,
                                    global_muted,
                                    has_multiple_stems,
                                    c,
                                );
                                ui.painter().hline(
                                    ui.max_rect().x_range(),
                                    ui.cursor().top(),
                                    Stroke::new(1.0_f32, c.border),
                                );
                                if changed {
                                    audio_mix_updated = Some(AudioStemMixConfig::default());
                                }
                                if lbl_clicked && has_multiple_stems {
                                    clicked_stem_for_waveform = Some(st.id.clone());
                                }
                            }
                            if let Some(clicked_id) = clicked_stem_for_waveform {
                                if ed.selected_stem_id.as_deref() == Some(clicked_id.as_str()) {
                                    ed.selected_stem_id = None;
                                } else {
                                    ed.selected_stem_id = Some(clicked_id);
                                }
                            }

                            if audio_mix_updated.is_some() {
                                audio_mix_updated =
                                    Some(ed.build_audio_mix_config(clip.has_separate_stems));
                            }

                            ui.add_space(20.0);

                            let kept_segs = ed.kept_segments_ms(dur);
                            let has_kept = !kept_segs.is_empty();
                            let has_multiple_parts = kept_segs.len() > 1;

                            if ed.busy {
                                let prog_snap = ed.export_progress.clone();
                                let pct = prog_snap
                                    .as_ref()
                                    .map(|p| p.percent)
                                    .unwrap_or(5.0)
                                    .clamp(0.0, 100.0);
                                let stage_lbl = prog_snap
                                    .as_ref()
                                    .map(|p| p.stage_label.as_str())
                                    .unwrap_or("Exporting");
                                ui.label(
                                    RichText::new(format!("{stage_lbl}, {pct:.0}%"))
                                        .size(12.0)
                                        .color(text_main),
                                );
                                ui.add_space(4.0);
                                let bar_w = right_col_w;
                                let (p_rect, _) = ui.allocate_exact_size(
                                    Vec2::new(bar_w, 6.0),
                                    Sense::hover(),
                                );
                                ui.painter()
                                    .rect_filled(p_rect, CornerRadius::same(2), c.surface_2);
                                let fill_w = (bar_w * (pct / 100.0)).clamp(2.0, bar_w);
                                ui.painter().rect_filled(
                                    Rect::from_min_size(
                                        p_rect.min,
                                        Vec2::new(fill_w, p_rect.height()),
                                    ),
                                    CornerRadius::same(2),
                                    accent_blue,
                                );
                                ui.add_space(8.0);
                                let btn_r = ui.add_sized(
                                    Vec2::new(right_col_w, 34.0),
                                    egui::Button::new(
                                        RichText::new("Cancel export")
                                            .size(12.0)
                                            .color(c.danger),
                                    )
                                    .fill(c.danger_soft)
                                    .stroke(Stroke::new(1.0_f32, c.danger))
                                    .rounding(CornerRadius::same(2)),
                                );
                                if btn_r.clicked() {
                                    cancel_save = true;
                                }
                            } else {
                                let exp_btn = ui.add_enabled(
                                    has_kept,
                                    egui::Button::new(
                                        RichText::new("Export")
                                            .size(12.5)
                                            .color(Color32::WHITE),
                                    )
                                    .fill(accent_blue)
                                    .stroke(Stroke::NONE)
                                    .rounding(CornerRadius::same(2))
                                    .min_size(Vec2::new(right_col_w, 36.0)),
                                );
                                if exp_btn.clicked() {
                                    trigger_save = true;
                                }

                                ui.add_space(8.0);

                                let second_lbl = if has_multiple_parts {
                                    "Save separate parts"
                                } else {
                                    "Save as new clip"
                                };
                                let save_new_btn = ui.add_enabled(
                                    has_kept,
                                    egui::Button::new(
                                        RichText::new(second_lbl)
                                            .size(12.0)
                                            .color(text_main),
                                    )
                                    .fill(c.bg)
                                    .stroke(Stroke::new(1.0_f32, card_border))
                                    .rounding(CornerRadius::same(2))
                                    .min_size(Vec2::new(right_col_w, 36.0)),
                                );
                                if save_new_btn.clicked() {
                                    if has_multiple_parts {
                                        trigger_save_parts = true;
                                    } else {
                                        trigger_save = true;
                                    }
                                }

                                if let Some(ref done_path) = ed.export_completed_path.clone() {
                                    ui.add_space(10.0);
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 12.0;
                                        ui.label(
                                            RichText::new("Saved")
                                                .size(11.5)
                                                .color(c.success),
                                        );
                                        if text_action_link(ui, "Open folder", text_sub, text_main)
                                            .clicked()
                                        {
                                            open_in_folder = Some(done_path.clone());
                                        }
                                        if text_action_link(ui, "Play", accent_blue, text_main)
                                            .clicked()
                                        {
                                            play_in_app = Some(done_path.clone());
                                        }
                                        if text_action_link(ui, "Play out", text_sub, text_main)
                                            .clicked()
                                        {
                                            open_file_in_default_player(done_path);
                                        }
                                    });
                                }
                            }
                        },
                    );
                });
            });

        if switch_to_inspect {
            if let Some(ref mut ed) = self.editor_state {
                ed.inspect_mode = true;
            }
        }
        if let Some(mix) = audio_mix_updated {
            if let Some(ref ed) = self.editor_state {
                ed.persist_project_state();
            }
            if let Some(ref tx) = worker_tx {
                let _ = tx.try_send(PreviewWorkerCmd::UpdateAudioMix(mix));
            }
        }

        if cancel_save {
            if let Some(ref mut ed) = self.editor_state {
                if let Some(ref flag) = ed.cancel_flag {
                    flag.store(true, Ordering::Relaxed);
                }
                ed.status_line = "Canceling...".to_string();
            }
        }
        if trigger_save {
            self.trigger_editor_save_copy(ctx);
        }
        if trigger_save_parts {
            self.trigger_editor_save_split_parts(ctx);
        }
        if export_stems_path.is_some() {
            self.trigger_editor_export_stems(ctx);
        }
        if let Some(p) = open_in_folder {
            self.spawn_open_in_explorer(p, ctx);
        }
        if let Some(p) = play_in_app {
            self.open_clip_path_in_viewer(p, ctx);
        }
        if close_editor {
            self.close_editor_session();
            self.view = ViewTab::Clips;
        }
    }

    fn render_cinema_audio_slider_row(
        ui: &mut egui::Ui,
        st: &mut AudioStemTrackState,
        app_icon: Option<&egui::TextureHandle>,
        is_selected_for_waveform: bool,
        any_solo: bool,
        global_muted: bool,
        has_multiple_stems: bool,
        c: ThemeColors,
    ) -> (bool, bool) {
        let mut changed = false;
        let stem_disabled = !st.usable;
        let global_muted = global_muted || stem_disabled;
        let effective_muted = global_muted
            || (any_solo && !st.solo)
            || (!any_solo && !st.enabled)
            || st.volume_pct == 0;
        let text_col = if effective_muted {
            c.text_3
        } else if is_selected_for_waveform {
            c.accent
        } else {
            c.text
        };

        let row_h = 28.0;
        let full_w = ui.available_width().max(150.0);
        let (row_rect, _) = ui.allocate_exact_size(Vec2::new(full_w, row_h), Sense::hover());

        let app_icon_space = if has_multiple_stems { 20.0 } else { 0.0 };
        let label_w = if has_multiple_stems { 78.0 } else { 64.0 };
        let solo_w = if has_multiple_stems { 20.0 } else { 0.0 };
        let pct_w = 40.0;
        let icon_w = 22.0;
        let gap = 6.0;
        let track_left = row_rect.left()
            + app_icon_space
            + label_w
            + if has_multiple_stems {
                solo_w + gap
            } else {
                0.0
            };
        let track_right = (row_rect.right() - pct_w - icon_w - gap * 2.0).max(track_left + 40.0);
        let cy = row_rect.center().y;

        if has_multiple_stems {
            let app_icon_rect = Rect::from_center_size(
                Pos2::new(row_rect.left() + 8.0, cy),
                Vec2::new(15.0, 15.0),
            );
            if let Some(tex) = app_icon {
                ui.painter().image(
                    tex.id(),
                    app_icon_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    c.stage_handle,
                );
            } else {
                ui.painter()
                    .rect_filled(app_icon_rect, CornerRadius::same(3), c.surface_2);
                ui.painter().rect_stroke(
                    app_icon_rect,
                    CornerRadius::same(3),
                    Stroke::new(1.0_f32, c.border_strong), egui::StrokeKind::Middle,);
                let initial = st
                    .label
                    .chars()
                    .next()
                    .map(|ch| ch.to_uppercase().to_string())
                    .unwrap_or_else(|| "A".to_string());
                ui.painter().text(
                    app_icon_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    initial,
                    FontId::proportional(9.5),
                    text_col,
                );
            }
        }

        let label_sense_rect = Rect::from_min_max(
            Pos2::new(row_rect.left(), row_rect.top()),
            Pos2::new(row_rect.left() + app_icon_space + label_w, row_rect.bottom()),
        );
        let lbl_resp = ui.interact(
            label_sense_rect,
            ui.make_persistent_id(("cinema_stem_lbl", &st.id)),
            Sense::click(),
        );
        if lbl_resp.hovered() && has_multiple_stems {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let label_clicked = lbl_resp.clicked();

        ui.painter().text(
            Pos2::new(row_rect.left() + app_icon_space, cy),
            egui::Align2::LEFT_CENTER,
            &st.label,
            FontId::proportional(12.0),
            text_col,
        );

        if has_multiple_stems {
            let solo_rect = Rect::from_center_size(
                Pos2::new(
                    row_rect.left() + app_icon_space + label_w + solo_w * 0.5,
                    cy,
                ),
                Vec2::new(solo_w, 18.0),
            );
            let s_resp = ui.interact(
                solo_rect,
                ui.make_persistent_id(("cinema_stem_solo", &st.id)),
                Sense::click(),
            );
            if s_resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if s_resp.clicked() && !global_muted {
                st.solo = !st.solo;
                changed = true;
            }
            let solo_bg = if st.solo {
                c.accent
            } else if s_resp.hovered() {
                c.border_strong
            } else {
                c.surface_2
            };
            let solo_text_col = if st.solo { c.accent_text } else { c.text_2 };
            ui.painter()
                .rect_filled(solo_rect, CornerRadius::same(3), solo_bg);
            ui.painter().text(
                solo_rect.center(),
                egui::Align2::CENTER_CENTER,
                "S",
                FontId::proportional(10.5),
                solo_text_col,
            );
        }

        let slider_sense_rect = Rect::from_min_max(
            Pos2::new(track_left - 4.0, row_rect.top()),
            Pos2::new(track_right + 4.0, row_rect.bottom()),
        );
        let s_resp = ui.interact(
            slider_sense_rect,
            ui.make_persistent_id(("cinema_stem_slider", &st.id)),
            Sense::click_and_drag(),
        );
        if s_resp.hovered() || s_resp.dragged() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if (s_resp.clicked() || s_resp.dragged()) && !global_muted {
            if let Some(pos) = s_resp.interact_pointer_pos() {
                let norm =
                    ((pos.x - track_left) / (track_right - track_left).max(1.0)).clamp(0.0, 1.0);
                let new_pct = ((norm * 200.0).round() as u32).clamp(0, 200);
                if new_pct != st.volume_pct {
                    st.volume_pct = new_pct;
                    if new_pct > 0 && !st.enabled {
                        st.enabled = true;
                    }
                    changed = true;
                }
            }
        }
        if s_resp.double_clicked() && !global_muted {
            st.volume_pct = 100;
            st.enabled = true;
            changed = true;
        }

        let bar_h = 4.0;
        let bg_bar = Rect::from_min_max(
            Pos2::new(track_left, cy - bar_h * 0.5),
            Pos2::new(track_right, cy + bar_h * 0.5),
        );
        ui.painter()
            .rect_filled(bg_bar, CornerRadius::same(2), c.border_strong);

        let disp_pct = if effective_muted { 0 } else { st.volume_pct };
        let frac = (disp_pct as f32 / 200.0).clamp(0.0, 1.0);
        let thumb_x = track_left + frac * (track_right - track_left);
        if frac > 0.005 {
            let fill_bar = Rect::from_min_max(
                Pos2::new(track_left, cy - bar_h * 0.5),
                Pos2::new(thumb_x, cy + bar_h * 0.5),
            );
            let fill_col = if effective_muted { c.text_3 } else { c.accent };
            ui.painter()
                .rect_filled(fill_bar, CornerRadius::same(2), fill_col);
        }

        let thumb_col = if effective_muted {
            c.text_3
        } else {
            c.stage_handle
        };
        let handle_rect = Rect::from_center_size(Pos2::new(thumb_x, cy), Vec2::new(7.0, 13.0));
        ui.painter()
            .rect_filled(handle_rect, CornerRadius::same(2), thumb_col);

        let right_status_lbl = if stem_disabled {
            "N/A".to_string()
        } else {
            format!("{disp_pct}%")
        };
        ui.painter().text(
            Pos2::new(track_right + gap + pct_w, cy),
            egui::Align2::RIGHT_CENTER,
            right_status_lbl,
            FontId::monospace(11.5),
            c.text_2,
        );

        let icon_rect = Rect::from_center_size(
            Pos2::new(row_rect.right() - icon_w * 0.5, cy),
            Vec2::new(icon_w, 22.0),
        );
        let i_resp = ui.interact(
            icon_rect,
            ui.make_persistent_id(("cinema_stem_mute_btn", &st.id)),
            Sense::click(),
        );
        if i_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let icon_col = if i_resp.hovered() { c.text } else { c.text_2 };
        Self::draw_speaker_vector_icon(ui.painter(), icon_rect.center(), effective_muted, icon_col);
        if i_resp.clicked() && !global_muted {
            st.enabled = !st.enabled;
            if st.enabled && st.volume_pct == 0 {
                st.volume_pct = 100;
            }
            changed = true;
        }

        (changed, label_clicked)
    }

    fn render_cinema_dropdown(
        ui: &mut egui::Ui,
        id_salt: &str,
        current: &mut String,
        options: &[&str],
        right_align_menu: bool,
        c: ThemeColors,
    ) {
        let w = ui.available_width().max(90.0);
        let h = 32.0;
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let popup_id = ui.make_persistent_id((id_salt, "popup"));
        let is_open = ui.memory(|m| m.is_popup_open(popup_id));
        let border_col = if is_open {
            c.accent
        } else if resp.hovered() {
            c.border_strong
        } else {
            c.border
        };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(7), c.surface_2);
        ui.painter()
            .rect_stroke(rect, CornerRadius::same(7), Stroke::new(1.0_f32, border_col), egui::StrokeKind::Middle,);

        if resp.clicked() {
            ui.memory_mut(|m| m.toggle_popup(popup_id));
        }

        let disp_text = if current == "Original" && id_salt == "editor_fps_dropdown" {
            "Original (60)"
        } else {
            current.as_str()
        };

        ui.painter().text(
            Pos2::new(rect.left() + 10.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            disp_text,
            FontId::proportional(12.0),
            c.text,
        );

        let chev_x = rect.right() - 13.0;
        let chev_y = rect.center().y;
        let chev_stroke = Stroke::new(1.5_f32, c.text_2);
        ui.painter().line_segment(
            [
                Pos2::new(chev_x - 3.5, chev_y - 1.5),
                Pos2::new(chev_x, chev_y + 2.0),
            ],
            chev_stroke,
        );
        ui.painter().line_segment(
            [
                Pos2::new(chev_x, chev_y + 2.0),
                Pos2::new(chev_x + 3.5, chev_y - 1.5),
            ],
            chev_stroke,
        );

        let _ = right_align_menu;
        egui::popup::popup_below_widget(
            ui,
            popup_id,
            &resp,
            egui::PopupCloseBehavior::CloseOnClick,
            |ui| {
                ui.set_min_width((w - 12.0).max(110.0));
                for &opt in options {
                    let is_sel = current == opt;
                    let r = ui.selectable_label(
                        is_sel,
                        RichText::new(opt).size(12.0).color(if is_sel {
                            c.accent
                        } else {
                            c.text
                        }),
                    );
                    if r.clicked() {
                        *current = opt.to_string();
                    }
                }
            },
        );
    }

    fn draw_speaker_vector_icon(
        painter: &egui::Painter,
        center: Pos2,
        muted: bool,
        col: egui::ecolor::Color32,
    ) {
        let stroke = Stroke::new(1.4_f32, col);
        let body = Rect::from_center_size(Pos2::new(center.x - 3.0, center.y), Vec2::new(3.2, 4.6));
        painter.rect_filled(body, CornerRadius::same(1), col);
        let cone = vec![
            Pos2::new(center.x - 1.8, center.y - 2.3),
            Pos2::new(center.x + 1.8, center.y - 5.0),
            Pos2::new(center.x + 1.8, center.y + 5.0),
            Pos2::new(center.x - 1.8, center.y + 2.3),
        ];
        painter.add(egui::Shape::convex_polygon(cone, col, Stroke::NONE));
        if muted {
            painter.line_segment(
                [
                    Pos2::new(center.x + 3.2, center.y - 2.6),
                    Pos2::new(center.x + 6.8, center.y + 2.6),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    Pos2::new(center.x + 6.8, center.y - 2.6),
                    Pos2::new(center.x + 3.2, center.y + 2.6),
                ],
                stroke,
            );
        } else {
            painter.line_segment(
                [
                    Pos2::new(center.x + 3.6, center.y - 2.2),
                    Pos2::new(center.x + 4.8, center.y),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    Pos2::new(center.x + 4.8, center.y),
                    Pos2::new(center.x + 3.6, center.y + 2.2),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    Pos2::new(center.x + 5.6, center.y - 3.8),
                    Pos2::new(center.x + 7.2, center.y),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    Pos2::new(center.x + 7.2, center.y),
                    Pos2::new(center.x + 5.6, center.y + 3.8),
                ],
                stroke,
            );
        }
    }
}