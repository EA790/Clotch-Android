#![allow(dead_code, unused_imports)]
use crate::gui::pages::tracker_page::{check_riot_lockfile_exists, MatchRecordModalState};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::Sender;
use eframe::egui::{
    self, Align, Color32, ColorImage, CursorIcon, FontId, Id, Key, Layout, Margin, Modifiers, Pos2,
    Rect, RichText, CornerRadius, ScrollArea, Sense, Stroke, TextureOptions, UiBuilder, Vec2,
};

use crate::audio::AudioInputDeviceInfo;
use crate::bridge::{
    role_column_label_for_game, LiveGameStateSnapshot, LocalLauncherIdentity, UiBridge,
    YearWrappedSummary,
};
use crate::clips::{self, *};
use crate::editor::{
    self, default_edited_output_path, AudioStemMixConfig, CutMode, EditJob, ResolutionPreset,
};
use crate::gui::components::*;
use crate::gui::theme::*;
use crate::gui::{ClotchGuiApp, UiAsyncMessage, ViewTab};
use crate::recorder::config::{
    AudioMode, Container, Fps, Keybind, KeybindsConfig, Quality, StorageMode,
};
use crate::stats::{GamePeriodStats, MatchStatsRecord, MonthlyStatsSummary};

fn is_non_competitive_tracker_app(raw: &str) -> bool {
    let low = raw.trim().to_lowercase();
    low.is_empty()
        || low == "desktop"
        || low == "discord"
        || low == "unknown"
        || low == "unknowngame"
        || low == "system"
        || low == "spotify"
        || low == "chrome"
        || low == "msedge"
        || low == "firefox"
        || low == "brave"
        || low == "obs"
        || low == "obs64"
        || low == "explorer"
}

impl ClotchGuiApp {
    pub(crate) fn refresh_stats_and_wrapped(&mut self) {
        if is_non_competitive_tracker_app(&self.stats_game_filter)
            && !self.stats_game_filter.eq_ignore_ascii_case("All")
        {
            self.stats_game_filter = "All".to_string();
        }
        let _ = self.bridge.reconcile_clips_with_stats(&self.clips);
        let g_filter = if self.stats_game_filter == "All" || self.stats_game_filter.is_empty() {
            None
        } else {
            Some(self.stats_game_filter.as_str())
        };
        self.stats_summary = self
            .bridge
            .query_local_stats_summary(self.stats_window_days, g_filter);
        if self.stats_summary.total_matches == 0 && self.stats_window_days != 0 {
            let all_time_sum = self.bridge.query_local_stats_summary(0, g_filter);
            if all_time_sum.total_matches > 0 {
                self.stats_window_days = 0;
                self.stats_summary = all_time_sum;
            }
        }
        let yr_opt = if self.wrapped_year_filter <= 0 {
            None
        } else {
            Some(self.wrapped_year_filter)
        };
        self.year_wrapped = self.bridge.query_year_wrapped(yr_opt, g_filter);
        if self.local_identities.is_empty() {
            self.local_identities = self.bridge.discover_local_identities();
        }
        self.live_game_state = self.bridge.query_live_game_state();
        self.riot_lockfile_online = check_riot_lockfile_exists();
        self.cached_clip_stats = self.bridge.query_data_driven_clip_stats(
            &self.clips,
            g_filter,
            self.stats_window_days,
        );
        self.cached_storage_breakdown = None;
    }

    /// The period selector, Sync and Add match controls, for the wide layout
    /// where they sit on the same line as the title.
    fn stats_header_actions(
        &mut self,
        ui: &mut egui::Ui,
        c: ThemeColors,
        trigger_refresh: &mut bool,
        trigger_sync_logs: &mut bool,
    ) {
        if !self.stats_subview_wrapped {
            if draw_ghost_button(ui, "+ Add match", self.match_modal.open, c).clicked() {
                self.match_modal = MatchRecordModalState {
                    open: true,
                    game: if self.stats_game_filter != "All" {
                        self.stats_game_filter.clone()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                };
            }
            let sync_lbl = if self.telemetry_sync_in_progress {
                "Syncing..."
            } else {
                "Sync games"
            };
            if draw_primary_button(ui, sync_lbl, !self.telemetry_sync_in_progress, c).clicked()
                && !self.telemetry_sync_in_progress
            {
                *trigger_sync_logs = true;
            }
            let mut period_label = match self.stats_window_days {
                7 => "7 days",
                30 => "30 days",
                90 => "90 days",
                _ => "All time",
            };
            if draw_segmented_buttons(
                ui,
                "stats_period_seg",
                &["7 days", "30 days", "90 days", "All time"],
                &mut period_label,
                c,
            ) {
                self.stats_window_days = match period_label {
                    "7 days" => 7,
                    "30 days" => 30,
                    "90 days" => 90,
                    _ => 0,
                };
                *trigger_refresh = true;
            }
        } else {
            let mut yr_label = if self.wrapped_year_filter == 2026 {
                "2026"
            } else {
                "All time"
            };
            if draw_segmented_buttons(ui, "wrapped_yr_seg", &["2026", "All time"], &mut yr_label, c) {
                self.wrapped_year_filter = if yr_label == "2026" { 2026 } else { 0 };
                *trigger_refresh = true;
            }
        }
    }

    pub(crate) fn render_stats_view(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        c: ThemeColors,
    ) {
        if self.last_live_state_poll.elapsed() >= Duration::from_secs(4) {
            self.last_live_state_poll = Instant::now();
            self.live_game_state = self.bridge.query_live_game_state();
            let now_lockfile = check_riot_lockfile_exists();
            if now_lockfile && !self.riot_lockfile_online {
                self.spawn_background_telemetry_sync(ctx, false);
            }
            self.riot_lockfile_online = now_lockfile;
        }

        let mut trigger_refresh = false;
        let mut trigger_sync_logs = false;
        let mut trigger_export_wrapped_png = false;
        let mut trigger_copy_wrapped_png = false;
        let mut delete_match_id: Option<String> = None;
        let mut edit_match_rec: Option<MatchStatsRecord> = None;
        let mut toggle_expand_match: Option<String> = None;
        let mut open_clip_id_from_match: Option<u64> = None;

        ScrollArea::vertical()
            .id_salt("tracker_telemetry_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut dash_back_clicked = false;
                ui.horizontal_wrapped(|ui| {
                    if self.can_navigate_back() {
                        if draw_ghost_button(ui, "← Back", false, c).clicked() {
                            dash_back_clicked = true;
                        }
                        ui.add_space(8.0);
                    }
                    ui.label(
                        RichText::new(if self.stats_subview_wrapped {
                            "Year Wrapped"
                        } else {
                            "Match Stats"
                        })
                        .size(19.5)
                        .strong()
                        .color(c.text),
                    );
                    if dash_back_clicked {
                        let _ = self.navigate_back();
                        return;
                    }
                    ui.add_space(10.0);

                    let mut mode_tab = if self.stats_subview_wrapped {
                        "Year Wrapped"
                    } else {
                        "Match stats"
                    };
                    if draw_segmented_buttons(
                        ui,
                        "stats_mode_seg",
                        &["Match stats", "Year Wrapped"],
                        &mut mode_tab,
                        c,
                    ) {
                        self.stats_subview_wrapped = mode_tab == "Year Wrapped";
                        trigger_refresh = true;
                    }

                    // A phone cannot fit the period selector, Sync and Add match
                    // beside the title, so those move to their own rows.
                    let narrow = ui.available_width() < NARROW_BREAKPOINT;

                    if narrow {
                        if !self.stats_subview_wrapped {
                            ui.add_space(8.0);
                            let mut period_label = match self.stats_window_days {
                                7 => "7 days",
                                30 => "30 days",
                                90 => "90 days",
                                _ => "All time",
                            };
                            if draw_segmented_buttons(
                                ui,
                                "stats_period_seg",
                                &["7 days", "30 days", "90 days", "All time"],
                                &mut period_label,
                                c,
                            ) {
                                self.stats_window_days = match period_label {
                                    "7 days" => 7,
                                    "30 days" => 30,
                                    "90 days" => 90,
                                    _ => 0,
                                };
                                trigger_refresh = true;
                            }
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                if draw_ghost_button(ui, "+ Add match", self.match_modal.open, c)
                                    .clicked()
                                {
                                    self.match_modal = MatchRecordModalState {
                                        open: true,
                                        game: if self.stats_game_filter != "All" {
                                            self.stats_game_filter.clone()
                                        } else {
                                            String::new()
                                        },
                                        ..Default::default()
                                    };
                                }
                                let sync_lbl = if self.telemetry_sync_in_progress {
                                    "Syncing..."
                                } else {
                                    "Sync games"
                                };
                                if draw_primary_button(ui, sync_lbl, !self.telemetry_sync_in_progress, c)
                                    .clicked()
                                    && !self.telemetry_sync_in_progress
                                {
                                    trigger_sync_logs = true;
                                }
                            });
                        } else {
                            let mut yr_label = if self.wrapped_year_filter == 2026 {
                                "2026"
                            } else {
                                "All time"
                            };
                            if draw_segmented_buttons(
                                ui,
                                "wrapped_yr_seg",
                                &["2026", "All time"],
                                &mut yr_label,
                                c,
                            ) {
                                self.wrapped_year_filter = if yr_label == "2026" {
                                    2026
                                } else {
                                    0
                                };
                                trigger_refresh = true;
                            }
                        }
                    } else {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            self.stats_header_actions(
                                ui,
                                c,
                                &mut trigger_refresh,
                                &mut trigger_sync_logs,
                            );
                        });
                    }
                });

                ui.add_space(10.0);

                let mut played_games: Vec<String> = self
                    .stats_summary
                    .per_game
                    .iter()
                    .filter(|(k, st)| st.matches_played > 0 && !is_non_competitive_tracker_app(k))
                    .map(|(k, _)| k.clone())
                    .collect();
                for clip in &self.clips {
                    let g = clip.game.trim();
                    if !is_non_competitive_tracker_app(g)
                        && !played_games.iter().any(|existing| {
                            existing.eq_ignore_ascii_case(g)
                                || pretty_game_title(existing)
                                    .eq_ignore_ascii_case(&pretty_game_title(g))
                        })
                    {
                        played_games.push(g.to_string());
                    }
                }
                played_games.sort_by(|a, b| pretty_game_title(a).cmp(&pretty_game_title(b)));
                for g in &self.available_games {
                    if !is_non_competitive_tracker_app(g)
                        && !played_games
                            .iter()
                            .any(|x| pretty_game_title(x).eq_ignore_ascii_case(&pretty_game_title(g)))
                    {
                        played_games.push(g.clone());
                    }
                }

                if !played_games.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let all_active = self.stats_game_filter == "All";
                        if draw_ghost_button(ui, "All games", all_active, c).clicked() {
                            self.stats_game_filter = "All".to_string();
                            trigger_refresh = true;
                        }
                        for g in &played_games {
                            let pretty = pretty_game_title(g);
                            let active = self.stats_game_filter.eq_ignore_ascii_case(g)
                                || pretty_game_title(&self.stats_game_filter)
                                    .eq_ignore_ascii_case(&pretty);
                            if draw_ghost_button(ui, &pretty, active, c).clicked() {
                                self.stats_game_filter = g.clone();
                                trigger_refresh = true;
                            }
                        }
                    });
                    ui.add_space(12.0);
                }

                if self.match_modal.open {
                    self.render_match_record_modal(ui, c, &mut trigger_refresh);
                    ui.add_space(14.0);
                }

                if self.stats_subview_wrapped {
                    self.render_year_wrapped_card_view(
                        ui,
                        c,
                        &mut trigger_export_wrapped_png,
                        &mut trigger_copy_wrapped_png,
                    );
                } else {
                    self.render_tracker_telemetry_view(
                        ui,
                        ctx,
                        c,
                        &mut edit_match_rec,
                        &mut delete_match_id,
                        &mut toggle_expand_match,
                        &mut open_clip_id_from_match,
                    );
                }
                ui.add_space(32.0);
            });

        if let Some(mid) = toggle_expand_match {
            if self.expanded_match_id.as_deref() == Some(mid.as_str()) {
                self.expanded_match_id = None;
            } else {
                self.expanded_match_id = Some(mid);
            }
        }
        if let Some(cid) = open_clip_id_from_match {
            if let Some(clip) = self.clips.iter().find(|c| c.id == cid).cloned() {
                self.close_editor_session();
                let dur = clip.duration_secs.max(1.0);
                let mut default_kf = Vec::new();
                let mut t = 0.0;
                while t <= dur {
                    default_kf.push((t * 100.0).round() / 100.0);
                    t += 2.0;
                }
                self.editor_state = Some(EditorViewState::from_clip(&clip, default_kf));
                self.navigate_to(ViewTab::Editor);
                self.request_editor_preview_frame(cid, clip.file_path, 0, ctx);
            }
        }
        if trigger_sync_logs {
            self.spawn_background_telemetry_sync(ctx, true);
        }
        if let Some(del_id) = delete_match_id {
            if self.bridge.delete_match_stats(&del_id).unwrap_or(false) {
                self.refresh_stats_and_wrapped();
                self.show_toast("Match deleted", None);
            }
        }
        if let Some(rec) = edit_match_rec {
            self.match_modal = MatchRecordModalState {
                open: true,
                editing_match_id: Some(rec.match_id.clone()),
                game: pretty_game_title(&rec.game),
                map: rec.map.clone(),
                mode: rec.mode.clone(),
                hero_or_team: rec.hero_or_team.clone().unwrap_or_default(),
                favorite_weapon: rec.favorite_weapon.clone().unwrap_or_default(),
                kills_str: rec.kills.to_string(),
                deaths_str: rec.deaths.to_string(),
                assists_str: rec.assists.to_string(),
                headshots_str: rec.headshots.to_string(),
                bodyshots_str: rec.bodyshots.map(|v| v.to_string()).unwrap_or_default(),
                legshots_str: rec.legshots.map(|v| v.to_string()).unwrap_or_default(),
                aces_str: rec.aces.to_string(),
                clutches_str: rec.clutches.to_string(),
                multikills_str: rec.multikills.to_string(),
                goals_str: rec.goals.to_string(),
                saves_str: rec.saves.to_string(),
                score_for_str: rec.score_for.map(|v| v.to_string()).unwrap_or_default(),
                score_against_str: rec.score_against.map(|v| v.to_string()).unwrap_or_default(),
                won_choice: match rec.won {
                    Some(true) => 1,
                    Some(false) => 2,
                    None => 0,
                },
            };
        }
        if trigger_refresh {
            self.refresh_stats_and_wrapped();
        }
        if trigger_export_wrapped_png || trigger_copy_wrapped_png {
            match export_wrapped_card_png(&self.year_wrapped, &self.active_clips_dir) {
                Ok(saved_path) => {
                    if trigger_copy_wrapped_png {
                        let _ = self.bridge.copy_file_to_clipboard(&saved_path);
                        self.show_toast(
                            "Card copied and saved as PNG",
                            Some(saved_path),
                        );
                    } else {
                        self.show_toast(
                            format!("Card saved to {}", saved_path.display()),
                            Some(saved_path),
                        );
                    }
                }
                Err(e) => {
                    self.show_toast(format!("Couldn't save card ({e}). Check your clips folder and try again."), None);
                }
            }
        }
    }

    pub(crate) fn render_year_wrapped_card_view(
        &self,
        ui: &mut egui::Ui,
        c: ThemeColors,
        trigger_export_png: &mut bool,
        trigger_copy_png: &mut bool,
    ) {
        let w = &self.year_wrapped;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            if draw_primary_button(ui, "Save as PNG", true, c).clicked() {
                *trigger_export_png = true;
            }
            if draw_ghost_button(ui, "Copy card", false, c).clicked() {
                *trigger_copy_png = true;
            }
            ui.label(
                RichText::new(
                    "saved locally, pick a game above for its own card",
                )
                .size(12.0)
                .color(c.text_3),
            );
        });
        ui.add_space(14.0);

        // 440 was the desktop minimum, which is wider than a phone's whole
        // content area, so the card overflowed and got clipped on the right.
        // On a narrow window it simply takes the width available.
        let avail = ui.available_width().max(200.0);
        let card_w = if avail < 440.0 { avail } else { avail.clamp(440.0, 680.0) };
        let card_h = 540.0f32;
        let (card_rect, _) = ui.allocate_exact_size(Vec2::new(card_w, card_h), Sense::hover());
        let p = ui.painter();

        p.rect_filled(card_rect, CornerRadius::same(12), c.surface);
        p.rect_filled(
            Rect::from_min_max(
                card_rect.min,
                Pos2::new(card_rect.max.x, card_rect.min.y + 135.0),
            ),
            CornerRadius {
                nw: 12,
                ne: 12,
                sw: 0,
                se: 0,
            },
            c.accent_soft,
        );
        p.line_segment(
            [
                Pos2::new(card_rect.min.x + 24.0, card_rect.min.y + 135.0),
                Pos2::new(card_rect.max.x - 24.0, card_rect.min.y + 135.0),
            ],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(59, 130, 246, 90)),
        );
        p.rect_stroke(
            card_rect,
            CornerRadius::same(12),
            Stroke::new(1.5_f32, c.accent), egui::StrokeKind::Middle,);

        let yr_str = if w.year > 0 {
            format!("Clotch Wrapped · {}", w.year)
        } else {
            "Clotch Wrapped · All time".to_string()
        };
        p.text(
            Pos2::new(card_rect.min.x + 26.0, card_rect.min.y + 28.0),
            egui::Align2::LEFT_CENTER,
            yr_str,
            FontId::proportional(12.0),
            c.accent,
        );

        let game_title = if w.game_filter.eq_ignore_ascii_case("All Games")
            || w.game_filter.eq_ignore_ascii_case("all")
        {
            "All games".to_string()
        } else {
            pretty_game_title(&w.game_filter)
        };
        p.text(
            Pos2::new(card_rect.max.x - 26.0, card_rect.min.y + 28.0),
            egui::Align2::RIGHT_CENTER,
            &game_title,
            FontId::proportional(12.0),
            c.text_2,
        );

        let shaped_identity = shape_arabic_for_egui(w.player_identity.as_deref().unwrap_or("You"));
        p.text(
            Pos2::new(card_rect.min.x + 26.0, card_rect.min.y + 62.0),
            egui::Align2::LEFT_CENTER,
            &shaped_identity,
            FontId::proportional(24.0),
            c.text,
        );
        p.text(
            Pos2::new(card_rect.min.x + 26.0, card_rect.min.y + 92.0),
            egui::Align2::LEFT_CENTER,
            &w.playstyle_title,
            FontId::proportional(14.5),
            c.accent,
        );
        p.text(
            Pos2::new(card_rect.min.x + 26.0, card_rect.min.y + 114.0),
            egui::Align2::LEFT_CENTER,
            &w.playstyle_subtitle,
            FontId::proportional(11.5),
            c.text_3,
        );

        let is_sports = w.total_goals > w.total_kills && w.total_goals > 0;
        let char_display = w
            .top_character_name
            .as_deref()
            .filter(|s| !s.is_empty() && *s != "Flex Specialist" && *s != "Unassigned")
            .unwrap_or("N/A")
            .to_string();
        let top_metrics = [
            (
                if is_sports { "Total goals" } else { "Total kills" },
                if is_sports {
                    format!("{}", w.total_goals)
                } else {
                    format!("{}", w.total_kills)
                },
                if is_sports {
                    format!("{} saves · {} assists", w.total_saves, w.total_assists)
                } else {
                    format!(
                        "K/D {:.2} · Best {} in one game",
                        w.kd_ratio, w.peak_kills_in_match
                    )
                },
            ),
            (
                "Win rate",
                format!("{:.1}%", w.win_rate_pct),
                format!("{} matches · {:.1} hrs", w.total_matches, w.total_hours),
            ),
            (
                w.top_character_label.as_str(),
                char_display,
                format!("Map: {}", w.favorite_map.as_deref().unwrap_or("N/A")),
            ),
        ];

        let m_gap = 12.0f32;
        let m_w = (card_w - 52.0 - m_gap * 2.0) / 3.0;
        for (idx, (m_lbl, m_val, m_sub)) in top_metrics.iter().enumerate() {
            let mx = card_rect.min.x + 26.0 + (idx as f32) * (m_w + m_gap);
            let m_rect =
                Rect::from_min_size(Pos2::new(mx, card_rect.min.y + 154.0), Vec2::new(m_w, 94.0));
            p.rect(
                m_rect,
                CornerRadius::same(8),
                c.surface_2,
                Stroke::new(1.0_f32, c.border), egui::StrokeKind::Middle,);
            p.text(
                Pos2::new(m_rect.min.x + 12.0, m_rect.min.y + 20.0),
                egui::Align2::LEFT_CENTER,
                *m_lbl,
                FontId::proportional(10.5),
                c.text_2,
            );
            p.text(
                Pos2::new(m_rect.min.x + 12.0, m_rect.min.y + 48.0),
                egui::Align2::LEFT_CENTER,
                m_val,
                FontId::proportional(20.0),
                c.text,
            );
            p.text(
                Pos2::new(m_rect.min.x + 12.0, m_rect.min.y + 74.0),
                egui::Align2::LEFT_CENTER,
                m_sub,
                FontId::proportional(10.5),
                c.text_3,
            );
        }

        let mid_rect = Rect::from_min_size(
            Pos2::new(card_rect.min.x + 26.0, card_rect.min.y + 264.0),
            Vec2::new(card_w - 52.0, 160.0),
        );
        p.rect(
            mid_rect,
            CornerRadius::same(8),
            c.surface_2,
            Stroke::new(1.0_f32, c.border), egui::StrokeKind::Middle,);
        p.text(
            Pos2::new(mid_rect.min.x + 16.0, mid_rect.min.y + 22.0),
            egui::Align2::LEFT_CENTER,
            "Shot accuracy",
            FontId::proportional(11.0),
            c.text_2,
        );

        let w_hs_pct = w.headshot_pct.or(w.headshot_kill_pct).unwrap_or(0.0);
        let w_bs_pct = w.bodyshot_pct.unwrap_or(0.0);
        let w_ls_pct = w.legshot_pct.unwrap_or(0.0);
        let w_bs_cnt = w.total_bodyshots.unwrap_or(0);
        let w_ls_cnt = w.total_legshots.unwrap_or(0);
        draw_hit_silhouette_vector(
            p,
            Pos2::new(mid_rect.min.x + 62.0, mid_rect.min.y + 96.0),
            w_hs_pct,
            w_bs_pct,
            w_ls_pct,
            c,
        );

        let tot_w_hits = w.total_headshots + w_bs_cnt + w_ls_cnt;
        let bx = mid_rect.min.x + 124.0;
        let bw = (mid_rect.max.x - bx - 20.0).max(100.0);
        for (idx, (lbl, pct, cnt, col)) in [
            (
                "Headshots",
                w_hs_pct,
                w.total_headshots,
                c.accent,
            ),
            (
                "Body shots",
                w_bs_pct,
                w_bs_cnt,
                Color32::from_rgb(56, 189, 248),
            ),
            (
                "Leg shots",
                w_ls_pct,
                w_ls_cnt,
                Color32::from_rgb(113, 113, 122),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let by = mid_rect.min.y + 52.0 + (idx as f32) * 36.0;
            p.text(
                Pos2::new(bx, by),
                egui::Align2::LEFT_CENTER,
                format!("{lbl} ({cnt})"),
                FontId::proportional(12.0),
                c.text_2,
            );
            p.text(
                Pos2::new(bx + bw, by),
                egui::Align2::RIGHT_CENTER,
                if tot_w_hits > 0 {
                    format!("{pct:.1}%")
                } else {
                    "N/A".to_string()
                },
                FontId::proportional(13.0),
                c.text,
            );
            let bg_r = Rect::from_min_size(Pos2::new(bx, by + 11.0), Vec2::new(bw, 7.0));
            p.rect_filled(bg_r, CornerRadius::same(4), c.border);
            if tot_w_hits > 0 {
                let fw = (bw * ((pct as f32) / 100.0).clamp(0.0, 1.0)).max(2.0);
                p.rect_filled(
                    Rect::from_min_size(bg_r.min, Vec2::new(fw, 7.0)),
                    CornerRadius::same(4),
                    col,
                );
            }
        }

        let bot_rect = Rect::from_min_size(
            Pos2::new(card_rect.min.x + 26.0, card_rect.min.y + 440.0),
            Vec2::new(card_w - 52.0, 74.0),
        );
        p.rect(
            bot_rect,
            CornerRadius::same(8),
            c.surface_2,
            Stroke::new(1.0_f32, c.border), egui::StrokeKind::Middle,);
        let peak_items = [
            ("Aces", format!("{}", w.total_aces)),
            ("Clutches", format!("{}", w.total_clutches)),
            ("Multikills", format!("{}", w.total_multikills)),
            ("MVPs", format!("{}", w.total_mvps)),
            ("Assists", format!("{}", w.total_assists)),
        ];
        let col_step = bot_rect.width() / (peak_items.len() as f32);
        for (i, (p_lbl, p_val)) in peak_items.iter().enumerate() {
            let cx = bot_rect.min.x + ((i as f32) + 0.5) * col_step;
            p.text(
                Pos2::new(cx, bot_rect.min.y + 24.0),
                egui::Align2::CENTER_CENTER,
                *p_lbl,
                FontId::proportional(10.0),
                c.text_2,
            );
            p.text(
                Pos2::new(cx, bot_rect.min.y + 50.0),
                egui::Align2::CENTER_CENTER,
                p_val,
                FontId::proportional(18.0),
                c.text,
            );
        }
    }
}

pub(crate) fn export_wrapped_card_png(
    w: &YearWrappedSummary,
    output_dir: &Path,
) -> Result<PathBuf, String> {
    let _ = std::fs::create_dir_all(output_dir);
    let width = 800u32;
    let height = 1000u32;
    let mut img = image::RgbaImage::new(width, height);

    for y in 0..height {
        for x in 0..width {
            let t = y as f32 / height as f32;
            let r = (10.0 * (1.0 - t) + 14.0 * t) as u8;
            let g = (14.0 * (1.0 - t) + 20.0 * t) as u8;
            let b = (24.0 * (1.0 - t) + 36.0 * t) as u8;
            img.put_pixel(x, y, image::Rgba([r, g, b, 255]));
        }
    }

    let fill_rect =
        |img: &mut image::RgbaImage, x0: u32, y0: u32, rw: u32, rh: u32, col: [u8; 4]| {
            for yy in y0..(y0 + rh).min(height) {
                for xx in x0..(x0 + rw).min(width) {
                    img.put_pixel(xx, yy, image::Rgba(col));
                }
            }
        };

    fill_rect(&mut img, 0, 0, width, 8, [59, 130, 246, 255]);
    fill_rect(&mut img, 32, 40, width - 64, 180, [18, 25, 42, 255]);
    fill_rect(&mut img, 32, 244, width - 64, 220, [16, 20, 30, 255]);
    fill_rect(&mut img, 32, 488, width - 64, 240, [16, 20, 30, 255]);
    fill_rect(&mut img, 32, 752, width - 64, 190, [16, 20, 30, 255]);

    let hs_pct_val = w.headshot_pct.or(w.headshot_kill_pct).unwrap_or(0.0) as f32;
    let bs_pct_val = w.bodyshot_pct.unwrap_or(0.0) as f32;
    let ls_pct_val = w.legshot_pct.unwrap_or(0.0) as f32;
    let hs_w = (((width - 140) as f32) * (hs_pct_val / 100.0).clamp(0.0, 1.0)) as u32;
    let bs_w = (((width - 140) as f32) * (bs_pct_val / 100.0).clamp(0.0, 1.0)) as u32;
    let ls_w = (((width - 140) as f32) * (ls_pct_val / 100.0).clamp(0.0, 1.0)) as u32;

    fill_rect(&mut img, 64, 540, width - 140, 22, [28, 34, 48, 255]);
    fill_rect(&mut img, 64, 540, hs_w.max(6), 22, [59, 130, 246, 255]);

    fill_rect(&mut img, 64, 600, width - 140, 22, [28, 34, 48, 255]);
    fill_rect(&mut img, 64, 600, bs_w.max(6), 22, [56, 189, 248, 255]);

    fill_rect(&mut img, 64, 660, width - 140, 22, [28, 34, 48, 255]);
    fill_rect(&mut img, 64, 660, ls_w.max(6), 22, [113, 113, 122, 255]);

    let clean_game = w
        .game_filter
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect::<String>();
    let file_name = format!("Clotch_Wrapped_{}_{}.png", w.year.max(2026), clean_game);
    let out_path = output_dir.join(file_name);
    img.save(&out_path)
        .map_err(|e| format!("Couldn't save PNG ({e})"))?;
    Ok(out_path)
}