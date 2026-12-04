#![allow(dead_code, unused_imports)]
use crate::gui::open_file_in_default_player;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::Sender;
use eframe::egui::{
    self, Align, Color32, ColorImage, CursorIcon, FontId, Id, Key, Layout, Margin, Modifiers, Pos2, Rect,
    RichText, CornerRadius, ScrollArea, Sense, Stroke, TextureOptions, UiBuilder, Vec2,
};

use crate::audio::AudioInputDeviceInfo;
use crate::bridge::{
    role_column_label_for_game, LiveGameStateSnapshot, LocalLauncherIdentity, UiBridge,
    YearWrappedSummary,
};
use crate::clips::{self, *};
use crate::editor::{self, default_edited_output_path, AudioStemMixConfig, CutMode, EditJob, ResolutionPreset};
use crate::stats::{GamePeriodStats, MatchStatsRecord, MonthlyStatsSummary};
use crate::gui::components::*;
use crate::gui::theme::*;
use crate::gui::{ClotchGuiApp, UiAsyncMessage, ViewTab};
use crate::recorder::config::{
    AudioMode, Container, Fps, Keybind, KeybindsConfig, Quality, StorageMode,
};

pub(crate) fn is_sports_game_name(game: &str) -> bool {
    let low = game.trim().to_ascii_lowercase();
    low.contains("rocket")
        || low.contains("fifa")
        || low.contains("fc")
        || low.contains("ea sports")
        || low.contains("rematch")
}

pub(crate) fn is_moba_game_name(game: &str) -> bool {
    let low = game.trim().to_ascii_lowercase();
    low.contains("league of legends")
        || low == "lol"
        || low.contains("dota")
}

pub(crate) fn classify_clip_date_bucket(clip: &ClipItem, now_secs: u64) -> &'static str {
    let dl = clip.date_label.trim();
    if dl.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("today")) {
        return "Today";
    }
    if dl
        .get(..9)
        .is_some_and(|p| p.eq_ignore_ascii_case("yesterday"))
    {
        return "Yesterday";
    }
    if clip.mtime_secs > 0 && now_secs >= clip.mtime_secs {
        let diff = now_secs - clip.mtime_secs;
        if diff < 86_400 {
            return "Today";
        }
        if diff < 172_800 {
            return "Yesterday";
        }
    }
    "Earlier"
}

pub(crate) fn format_card_subtitle(clip: &ClipItem) -> String {
    let game = pretty_game_title(&clip.game);
    let time_part = clip
        .date_label
        .split('·')
        .last()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(clip.date_label.as_str());
    let detail = if !clip.weapon.trim().is_empty() && !clip.weapon.eq_ignore_ascii_case("Unknown") {
        clip.weapon.trim()
    } else if !clip.map.trim().is_empty() && !clip.map.eq_ignore_ascii_case("Unknown") {
        clip.map.trim()
    } else if !clip.mode.trim().is_empty() && !clip.mode.eq_ignore_ascii_case("Unknown") {
        clip.mode.trim()
    } else {
        ""
    };
    if !detail.is_empty() && !game.eq_ignore_ascii_case("Desktop") {
        format!("{game} · {detail} · {time_part}")
    } else if !game.is_empty() && !game.eq_ignore_ascii_case("Desktop") {
        format!("{game} · {time_part}")
    } else {
        time_part.to_string()
    }
}

/// Guidance shown after a clip is copied to the clipboard.
///
/// The desktop build pastes into another app with Ctrl+V; a phone has no
/// keyboard, so the wording has to name the share sheet instead.
pub(crate) fn copy_clip_toast() -> &'static str {
    #[cfg(not(target_os = "android"))]
    {
        "Clip copied, hit Ctrl+V in Discord"
    }
    #[cfg(target_os = "android")]
    {
        "Clip copied - paste it into Discord or your gallery"
    }
}

/// Width of a label at a given size, measured with the real font.
fn nav_text_width(painter: &egui::Painter, text: &str, size: f32) -> f32 {
    painter
        .layout_no_wrap(
            text.to_string(),
            FontId::proportional(size),
            egui::Color32::WHITE,
        )
        .size()
        .x
}

/// Largest size, and if necessary shortest label, that fits a nav cell.
///
/// The previous version guessed "about half an em per character", which was
/// wrong often enough that "Highlights" still ran into "Replays" on a phone.
/// Measuring the actual galley is exact.
fn fit_nav_label(painter: &egui::Painter, label: &str, cell_w: f32) -> (String, f32) {
    const BASE: f32 = 12.0;
    const MIN: f32 = 9.0;
    let usable = (cell_w - 10.0).max(16.0);

    if nav_text_width(painter, label, BASE) <= usable {
        return (label.to_string(), BASE);
    }

    // Shrink before truncating: a smaller word stays readable, "Highl…" does
    // not.
    let base_w = nav_text_width(painter, label, BASE);
    let scaled = (BASE * usable / base_w).clamp(MIN, BASE);
    if nav_text_width(painter, label, scaled) <= usable {
        return (label.to_string(), scaled);
    }

    let chars: Vec<char> = label.chars().collect();
    for take in (1..chars.len()).rev() {
        let mut candidate: String = chars.iter().take(take).collect();
        candidate.push('\u{2026}');
        if nav_text_width(painter, &candidate, MIN) <= usable {
            return (candidate, MIN);
        }
    }
    ("\u{2026}".to_string(), MIN)
}

impl ClotchGuiApp {
    /// Navigation for phone-sized windows.
    ///
    /// The desktop rail carries filters, game list and app tabs in one column.
    /// On a phone that column would take half the screen, so only the five
    /// destinations a user needs constantly move here and the game list becomes
    /// a chip strip inside the clips view.
    pub(crate) fn render_bottom_nav(&mut self, ui: &mut egui::Ui, _ctx: &egui::Context, c: ThemeColors) {
        let (highlights_count, replays_count, _fav_count) = self.cached_sidebar_counts;
        let items: [(&str, &str, Option<usize>, bool); 5] = [
            (
                "All clips",
                "All",
                Some(self.clips.len()),
                self.view == ViewTab::Clips && self.filter == "All",
            ),
            (
                "Highlights",
                "Highlights",
                Some(highlights_count),
                self.view == ViewTab::Clips && self.filter == "Highlights",
            ),
            (
                "Replays",
                "Replays",
                Some(replays_count),
                self.view == ViewTab::Clips && self.filter == "Replays",
            ),
            ("Stats", "__STATS__", None, self.view == ViewTab::Stats),
            (
                "Settings",
                "__SETTINGS__",
                None,
                self.view == ViewTab::Settings,
            ),
        ];

        // `available_height` is zero inside a horizontal layout, which made the
        // click targets zero-sized: the labels drew but no tap ever hit them.
        // The panel's own height is the right value.
        let bar_h = ui.max_rect().height().max(40.0);
        let bar_w = ui.available_width();
        ui.horizontal(|ui| {
            let cell_w = (bar_w / items.len() as f32).floor();
            for (label, target, badge, active) in items {
                let (rect, resp) = ui.allocate_exact_size(
                    Vec2::new(cell_w, bar_h),
                    Sense::click(),
                );
                if active {
                    // A 2px rule on top matches the rail's accent-soft selected
                    // state without adding a new colour.
                    ui.painter().rect_filled(
                        Rect::from_min_max(rect.min, Pos2::new(rect.max.x, rect.min.y + 2.0)),
                        CornerRadius::ZERO,
                        c.accent,
                    );
                }
                if resp.clicked() {
                    if self.recording_keybind_slot.is_some() {
                        self.recording_keybind_slot = None;
                        self.bridge.set_hotkeys_paused(false);
                    }
                    match target {
                        "__STATS__" => self.navigate_to(ViewTab::Stats),
                        "__SETTINGS__" => self.navigate_to(ViewTab::Settings),
                        f_val => {
                            self.navigate_to(ViewTab::Clips);
                            self.filter = f_val.to_string();
                            self.filters_dirty = true;
                        }
                    }
                }
                let text_col = if active { c.text } else { c.text_2 };
                let label_y = rect.center().y - if badge.is_some() { 5.0 } else { 0.0 };
                // Five tabs across a phone leaves ~75 pt each, and "Highlights"
                // is wider than that at 12 pt. Shrink to fit the cell, then
                // ellipsize, so labels never overlap their neighbours.
                let (fitted, size) = fit_nav_label(ui.painter(), label, cell_w);
                ui.painter().text(
                    Pos2::new(rect.center().x, label_y),
                    egui::Align2::CENTER_CENTER,
                    fitted,
                    FontId::proportional(size),
                    text_col,
                );
                if let Some(cnt) = badge {
                    ui.painter().text(
                        Pos2::new(rect.center().x, label_y + 14.0),
                        egui::Align2::CENTER_CENTER,
                        cnt.to_string(),
                        FontId::proportional(10.5),
                        c.text_3,
                    );
                }
            }
        });
    }

    pub(crate) fn render_right_sidebar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, c: ThemeColors) {
        self.rebuild_filters_and_games_if_needed();

        let total_clips = self.clips.len();
        let (highlights_count, replays_count, fav_count) = self.cached_sidebar_counts;

        ui.add_space(16.0);
        ui.horizontal(|ui| {
            ui.add_space(16.0);
            ui.label(
                RichText::new("Clotch")
                    .size(15.0)
                    .color(c.text),
            );
        });

        ui.add_space(16.0);

        let nav_items: [(&str, &str, &str, Option<usize>, bool); 6] = [
            (
                "grid",
                "All clips",
                "All",
                Some(total_clips),
                (self.view == ViewTab::Clips || self.view == ViewTab::Editor)
                    && self.filter == "All",
            ),
            (
                "play",
                "Highlights",
                "Highlights",
                Some(highlights_count),
                (self.view == ViewTab::Clips || self.view == ViewTab::Editor)
                    && self.filter == "Highlights",
            ),
            (
                "clock",
                "Replays",
                "Replays",
                Some(replays_count),
                (self.view == ViewTab::Clips || self.view == ViewTab::Editor)
                    && self.filter == "Replays",
            ),
            (
                "star",
                "Favorites",
                "Favorites",
                Some(fav_count),
                (self.view == ViewTab::Clips || self.view == ViewTab::Editor)
                    && self.filter == "Favorites",
            ),
            (
                "stats",
                "Stats",
                "__STATS__",
                None,
                self.view == ViewTab::Stats,
            ),
            (
                "settings",
                "Settings",
                "__SETTINGS__",
                None,
                self.view == ViewTab::Settings,
            ),
        ];

        for (icon_kind, label, filter_key, badge_opt, is_active) in nav_items {
            if draw_sidebar_nav_row(ui, icon_kind, label, badge_opt, is_active, None, c).clicked() {
                if self.recording_keybind_slot.is_some() {
                    self.recording_keybind_slot = None;
                    self.bridge.set_hotkeys_paused(false);
                }
                match filter_key {
                    "__STATS__" => {
                        self.navigate_to(ViewTab::Stats);
                    }
                    "__SETTINGS__" => {
                        self.navigate_to(ViewTab::Settings);
                    }
                    f_val => {
                        self.navigate_to(ViewTab::Clips);
                        self.filter = f_val.to_string();
                        self.filters_dirty = true;
                    }
                }
            }
            ui.add_space(1.0);
        }

        let mut nav_game_clicked: Option<String> = None;
        if !self.cached_game_rows.is_empty() {
            ui.add_space(18.0);
            ui.horizontal(|ui| {
                ui.add_space(16.0);
                ui.label(RichText::new("Games").size(11.5).color(c.text_3));
            });
            ui.add_space(6.0);

            let avail_h = (ui.available_height() - 56.0).max(60.0);
            ScrollArea::vertical()
                .id_salt("left_sidebar_games_scroll")
                .max_height(avail_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (raw_g, pretty_g, cnt, dot_col) in &self.cached_game_rows {
                        let is_active = (self.view == ViewTab::Clips || self.view == ViewTab::Editor)
                            && (self.filter.eq_ignore_ascii_case(raw_g)
                                || pretty_game_title(&self.filter)
                                    .eq_ignore_ascii_case(pretty_g));
                        if draw_sidebar_nav_row(
                            ui,
                            "",
                            pretty_g,
                            Some(*cnt),
                            is_active,
                            Some(*dot_col),
                            c,
                        )
                        .clicked()
                        {
                            nav_game_clicked = Some(raw_g.clone());
                        }
                        ui.add_space(1.0);
                    }
                });
        }
        if let Some(raw_g) = nav_game_clicked {
            self.navigate_to(ViewTab::Clips);
            self.filter = raw_g;
            self.filters_dirty = true;
        }

        ui.with_layout(Layout::bottom_up(Align::Center), |ui| {
            ui.add_space(8.0);
            let pill_w = (ui.available_width() - 12.0).max(140.0);
            let (pill_rect, pill_resp) =
                ui.allocate_exact_size(Vec2::new(pill_w, 32.0), Sense::click());
            if pill_resp.hovered() {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
            }
            let pill_fill = if pill_resp.hovered() {
                Color32::from_rgb(29, 78, 216)
            } else {
                c.accent
            };
            ui.painter()
                .rect_filled(pill_rect, CornerRadius::same(2), pill_fill);
            let status_label = if !self.status_text.is_empty()
                && self.status_text != "Ready"
                && !self.status_text.starts_with("Idle")
            {
                self.status_text.as_str()
            } else {
                "Recording on"
            };
            ui.painter().text(
                Pos2::new(pill_rect.min.x + 12.0, pill_rect.center().y),
                egui::Align2::LEFT_CENTER,
                status_label,
                FontId::proportional(12.0),
                Color32::WHITE,
            );
            if pill_resp.clicked() {
                self.bridge.trigger_save_replay();
                self.show_toast("Saving replay...", None);
            }
        });
    }

    pub(crate) fn compute_library_summary_kpis(&self) -> [(String, String); 5] {
        let total_clips = self.filtered_indices.len();
        let active_game_filter = match self.filter.as_str() {
            "All" | "Highlights" | "Replays" | "Favorites" => None,
            g => Some(g),
        };
        let is_sports = active_game_filter.map_or(false, is_sports_game_name);
        let is_moba = active_game_filter.map_or(false, is_moba_game_name);

        let mut total_kills = 0u64;
        let mut total_aces = 0u64;
        let mut total_clutches = 0u64;
        let mut total_multikills = 0u64;
        let mut total_goals = 0u64;
        let mut total_saves = 0u64;
        let mut total_assists = 0u64;
        let mut total_overtime = 0u64;
        let mut total_objectives = 0u64;

        for &idx in &self.filtered_indices {
            let Some(clip) = self.clips.get(idx) else {
                continue;
            };
            total_kills += inferred_clip_kills(clip) as u64;
            let tag_low = clip.tag.trim().to_ascii_lowercase();
            let title_low = clip.display_title.to_ascii_lowercase();
            if clip.primary_highlight == CanonicalHighlightKind::Ace
                || tag_low == "ace"
                || tag_low.contains("penta")
            {
                total_aces += 1;
            }
            if clip.primary_highlight == CanonicalHighlightKind::Clutch || tag_low.contains("clutch") {
                total_clutches += 1;
            }
            if clip.primary_highlight == CanonicalHighlightKind::Multikill
                || tag_low.contains("multi")
                || tag_low.contains("2k")
                || tag_low.contains("3k")
                || tag_low.contains("4k")
            {
                total_multikills += 1;
            }
            if clip.primary_highlight == CanonicalHighlightKind::Goal || tag_low.contains("goal") {
                total_goals += 1;
            }
            if clip.primary_highlight == CanonicalHighlightKind::Save || tag_low.contains("save") || title_low.contains("save") {
                total_saves += 1;
            }
            if tag_low.contains("assist") || title_low.contains("assist") {
                total_assists += 1;
            }
            if title_low.contains("overtime") || tag_low.contains("overtime") {
                total_overtime += 1;
            }
            for ev in &clip.events {
                let ek = ev.kind.to_ascii_lowercase();
                if ek.contains("goal") {
                    total_goals += 1;
                } else if ek.contains("save") || ek.contains("savior") {
                    total_saves += 1;
                } else if ek.contains("assist") || ek.contains("playmaker") {
                    total_assists += 1;
                } else if ek.contains("dragon")
                    || ek.contains("baron")
                    || ek.contains("herald")
                    || ek.contains("objective")
                {
                    total_objectives += 1;
                }
            }
        }

        let recorded_deaths: u64 = self
            .stats_summary
            .per_game
            .values()
            .filter(|g| {
                active_game_filter.map_or(true, |af| {
                    g.game.eq_ignore_ascii_case(af)
                        || pretty_game_title(&g.game).eq_ignore_ascii_case(&pretty_game_title(af))
                })
            })
            .map(|g| g.deaths as u64)
            .sum();

        if is_sports {
            [
                (total_clips.to_string(), "Clips".to_string()),
                (total_goals.max(total_kills).to_string(), "Goals".to_string()),
                (total_saves.to_string(), "Saves".to_string()),
                (total_assists.to_string(), "Assists".to_string()),
                (total_overtime.max(total_clutches).to_string(), "Overtime".to_string()),
            ]
        } else if is_moba {
            [
                (total_clips.to_string(), "Clips".to_string()),
                (total_kills.to_string(), "Kills".to_string()),
                (total_aces.to_string(), "Pentakills".to_string()),
                (total_multikills.to_string(), "Multikills".to_string()),
                (total_objectives.max(recorded_deaths).to_string(), "Objectives".to_string()),
            ]
        } else {
            [
                (total_clips.to_string(), "Clips".to_string()),
                (total_kills.to_string(), "Kills".to_string()),
                (total_aces.to_string(), "Aces".to_string()),
                (total_clutches.to_string(), "Clutches".to_string()),
                (recorded_deaths.to_string(), "Deaths".to_string()),
            ]
        }
    }

    pub(crate) fn render_clips_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, c: ThemeColors) {
        self.rebuild_filters_and_games_if_needed();

        let mut open_clips_folder = false;
        let mut trigger_rescan = false;

        // Title, search and actions share one row on desktop. A phone cannot fit
        // all three, so the title stays on top and the controls drop below it.
        let narrow_header = ui.available_width() < NARROW_BREAKPOINT;
        let scan_label = if self.scan_in_progress {
            "Scanning..."
        } else {
            "Refresh"
        };
        if narrow_header {
            ui.label(
                RichText::new(self.cached_header_title.as_str())
                    .size(19.0)
                    .color(c.text),
            );
            ui.add_space(8.0);
            // Search takes the whole row; the two actions go underneath. Side
            // by side they collided at phone width, drawing "Open folder" and
            // "Refresh" on top of the search placeholder.
            self.render_search_box(ui, c);
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                if text_action_link(ui, "Open folder", c.text_2, c.text).clicked() {
                    open_clips_folder = true;
                }
                if text_action_link(ui, scan_label, c.text_2, c.text).clicked()
                    && !self.scan_in_progress
                {
                    trigger_rescan = true;
                }
            });
        } else {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(self.cached_header_title.as_str())
                        .size(20.0)
                        .color(c.text),
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 16.0;
                    if text_action_link(ui, scan_label, c.text_2, c.text).clicked()
                        && !self.scan_in_progress
                    {
                        trigger_rescan = true;
                    }
                    if text_action_link(ui, "Open folder", c.text_2, c.text).clicked() {
                        open_clips_folder = true;
                    }
                    self.render_search_box(ui, c);
                });
            });
        }

        if open_clips_folder {
            let active_game_filter = match self.filter.as_str() {
                "All" | "Highlights" | "Replays" | "Favorites" => None,
                g => Some(g.to_string()),
            };
            self.spawn_open_clips_folder(active_game_filter, ctx);
        }
        if trigger_rescan {
            self.spawn_background_library_scan(ctx);
        }

        ui.add_space(16.0);

        // The five summary numbers sit in one row on desktop. On a phone each
        // cell would be about 60px wide, too narrow for "12h 04m", so they wrap
        // into a grid instead: 3 across on a phone, all 5 on anything wider.
        let strip_w = ui.available_width().max(200.0);
        // "Clutches" needs about 90 pt; three cells on a 340 pt screen leaves
        // ~113 each but the value font eats the rest, so the narrowest phones
        // get two columns and the taller grid.
        // One per row on a phone: five numbers across 378 pt gave each cell
        // ~75 pt, which clipped "Clutches" and made every column look cramped.
        // Stacked, each label has the full width and the list reads like the
        // stats it is. Narrow tablets get three, wide windows all five.
        let per_row = if strip_w < 430.0 {
            1
        } else if strip_w < 620.0 {
            3
        } else {
            5
        };
        let rows = (self.cached_kpis.len() + per_row - 1) / per_row;
        let cell_h = if per_row == 1 { 44.0 } else { 58.0 };
        let strip_h = cell_h * rows as f32;
        let (strip_rect, _) = ui.allocate_exact_size(Vec2::new(strip_w, strip_h), Sense::hover());
        ui.painter().rect_stroke(
            strip_rect,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, c.border), egui::StrokeKind::Middle,);
        let cell_w = strip_w / per_row as f32;
        for (i, (val_str, lbl_str)) in self.cached_kpis.iter().enumerate() {
            let col = i % per_row;
            let row = i / per_row;
            let cell = Rect::from_min_size(
                Pos2::new(
                    strip_rect.min.x + (col as f32) * cell_w,
                    strip_rect.min.y + (row as f32) * cell_h,
                ),
                Vec2::new(cell_w, cell_h),
            );
            if col > 0 {
                ui.painter().vline(cell.min.x, cell.y_range(), Stroke::new(1.0_f32, c.border));
            }
            if row > 0 {
                ui.painter().hline(
                    strip_rect.x_range(),
                    cell.min.y,
                    Stroke::new(1.0_f32, c.border),
                );
            }
            let pad = if strip_w < 520.0 { 10.0 } else { 16.0 };
            if per_row == 1 {
                // One column: value on the left, label on the right of the same
                // line, so five stats take five short rows instead of a tall
                // stack of two-line cells.
                let val_sz = 17.0;
                ui.painter().text(
                    Pos2::new(cell.min.x + pad, cell.center().y),
                    egui::Align2::LEFT_CENTER,
                    val_str.as_str(),
                    FontId::proportional(val_sz),
                    c.text,
                );
                // Right-aligned label, sized to the longest so the column of
                // labels lines up as a column.
                ui.painter().text(
                    Pos2::new(cell.max.x - pad, cell.center().y),
                    egui::Align2::RIGHT_CENTER,
                    lbl_str.as_str(),
                    FontId::proportional(12.0),
                    c.text_3,
                );
            } else {
                ui.painter().text(
                    Pos2::new(cell.min.x + pad, cell.min.y + 21.0),
                    egui::Align2::LEFT_CENTER,
                    val_str.as_str(),
                    FontId::proportional(if strip_w < 520.0 { 17.0 } else { 22.0 }),
                    c.text,
                );
                ui.painter().text(
                    Pos2::new(cell.min.x + pad, cell.min.y + 42.0),
                    egui::Align2::LEFT_CENTER,
                    lbl_str.as_str(),
                    FontId::proportional(11.0),
                    c.text_3,
                );
            }
        }

        ui.add_space(20.0);

        if self.clips.is_empty() {
            // Desktop saves clips with a global hotkey; Android has no such key,
            // so pointing at one would be advice the user cannot follow.
            #[cfg(not(target_os = "android"))]
            let empty_msg = format!(
                "No clips in {} yet. Hit {} in game to save one",
                self.active_clips_dir_label,
                self.bridge.recorder_config().keybinds.replay_clip.label
            );
            #[cfg(target_os = "android")]
            let empty_msg = format!(
                "No clips in {} yet. Tap Save replay while a game is open.",
                self.active_clips_dir_label
            );
            ui.add_space(36.0);
            // Centred, and wrapped rather than truncated: the message contains
            // an absolute Android path that is wider than a phone screen, so a
            // single-line label ran off the right edge.
            ui.vertical_centered(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(empty_msg).size(13.5).color(c.text_3),
                    )
                    .wrap(),
                );
            });
            return;
        }

        if self.filtered_indices.is_empty() {
            ui.add_space(36.0);
            ui.label(
                RichText::new("no clips match that search")
                    .size(13.5)
                    .color(c.text_3),
            );
            return;
        }

        let mut open_Clip_details_id: Option<u64> = None;
        let mut open_editor_direct_id: Option<u64> = None;
        let mut toggle_fav_id: Option<u64> = None;
        let mut start_rename_id: Option<(u64, String)> = None;
        let mut finish_rename_id: Option<u64> = None;
        let mut cancel_rename = false;
        let mut compress_discord_id: Option<u64> = None;
        let mut copy_clip_id: Option<u64> = None;
        let mut ask_delete_id: Option<u64> = None;
        let mut confirm_delete_id: Option<u64> = None;
        let mut cancel_delete = false;

        let mut visible_clip_jobs: Vec<(usize, u64, ThumbnailPriority)> = Vec::new();

        ScrollArea::vertical()
            .id_salt("clips_grid_scroll")
            .auto_shrink([false, false])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
            .show_viewport(ui, |ui, vp| {
                let card_item_spacing_y = ui.spacing().item_spacing.y;
                ui.spacing_mut().item_spacing.y = 0.0;
                let avail_w = (ui.available_width() - 4.0).floor().max(200.0);
                let cols = if avail_w >= 1120.0 {
                    4usize
                } else if avail_w >= 780.0 {
                    3usize
                } else if avail_w >= 480.0 {
                    2usize
                } else {
                    1usize
                };
                let gap_x = 18.0f32;
                let gap_y = 22.0f32;
                let card_w = ((avail_w - gap_x * ((cols - 1) as f32)) / (cols as f32))
                    .floor()
                    .max(190.0);
                let thumb_h = (card_w * 9.0 / 16.0).floor();
                let row_h = thumb_h + 54.0;
                let any_popup_open = ui.memory(|m| m.any_popup_open());

                let grid_key = (self.filters_rev, cols, row_h.to_bits(), 0u32);
                if self.cached_grid.key != grid_key {
                    self.cached_grid.key = grid_key;
                    self.cached_grid.rows.clear();
                    self.cached_grid.card_indices.clear();
                    let mut cur_bucket: Option<&'static str> = None;
                    let mut bucket_start = 0usize;
                    let mut y = 0.0f32;
                    let mut bucket_ord = 0usize;
                    let flush_bucket = |b_label: &'static str,
                                        b_indices: &[usize],
                                        b_ord: usize,
                                        y: &mut f32,
                                        rows: &mut Vec<crate::gui::ClipGridRow>,
                                        card_buf: &mut Vec<usize>| {
                        if b_indices.is_empty() {
                            return;
                        }
                        let top_pad = if b_ord > 0 { 10.0 } else { 0.0 };
                        let header_h = top_pad + 18.0 + 10.0;
                        rows.push(crate::gui::ClipGridRow {
                            y0: *y,
                            y1: *y + header_h,
                            kind: crate::gui::ClipRowKind::Header(b_label, top_pad),
                        });
                        *y += header_h;
                        for chunk in b_indices.chunks(cols) {
                            let start = card_buf.len();
                            card_buf.extend_from_slice(chunk);
                            let h = row_h + gap_y;
                            rows.push(crate::gui::ClipGridRow {
                                y0: *y,
                                y1: *y + h,
                                kind: crate::gui::ClipRowKind::Cards(start, chunk.len()),
                            });
                            *y += h;
                        }
                    };
                    for i in 0..self.filtered_indices.len() {
                        let c_idx = self.filtered_indices[i];
                        let b_name = self
                            .card_meta
                            .get(c_idx)
                            .map(|m| m.date_bucket)
                            .unwrap_or("Earlier");
                        if cur_bucket != Some(b_name) {
                            if let Some(prev_lbl) = cur_bucket {
                                flush_bucket(
                                    prev_lbl,
                                    &self.filtered_indices[bucket_start..i],
                                    bucket_ord,
                                    &mut y,
                                    &mut self.cached_grid.rows,
                                    &mut self.cached_grid.card_indices,
                                );
                                bucket_ord += 1;
                            }
                            cur_bucket = Some(b_name);
                            bucket_start = i;
                        }
                    }
                    if let Some(last_lbl) = cur_bucket {
                        flush_bucket(
                            last_lbl,
                            &self.filtered_indices[bucket_start..],
                            bucket_ord,
                            &mut y,
                            &mut self.cached_grid.rows,
                            &mut self.cached_grid.card_indices,
                        );
                    }
                    self.cached_grid.total_h = y;
                }

                let rows = &self.cached_grid.rows;
                let card_indices = &self.cached_grid.card_indices;
                let total_h = self.cached_grid.total_h;
                let clips = &self.clips;
                let card_meta = &self.card_meta;
                let thumb_cache = &mut self.thumb_cache;
                let renaming_id = self.renaming_clip_id;
                let confirm_del_id = self.confirm_delete_clip_id;
                let rename_buf = &mut self.rename_buffer;
                let rename_focus = &mut self.rename_focus_requested;

                let pf_pad = (row_h + gap_y) * 2.0;
                let vis_start = rows.partition_point(|r| r.y1 < vp.min.y).min(rows.len());
                let vis_end = rows
                    .partition_point(|r| r.y0 <= vp.max.y)
                    .clamp(vis_start, rows.len());
                let pf_start = rows
                    .partition_point(|r| r.y1 < (vp.min.y - pf_pad))
                    .min(rows.len());
                let pf_end = rows
                    .partition_point(|r| r.y0 <= (vp.max.y + pf_pad))
                    .clamp(pf_start, rows.len());

                for row_pos in pf_start..pf_end {
                    if let crate::gui::ClipRowKind::Cards(start, len) = rows[row_pos].kind {
                        let is_vis = row_pos >= vis_start && row_pos < vis_end;
                        let prio = if is_vis {
                            ThumbnailPriority::Visible
                        } else {
                            ThumbnailPriority::Neighbour
                        };
                        for &clip_idx in &card_indices[start..start + len] {
                            if let Some(clip_ref) = clips.get(clip_idx) {
                                if !clip_ref.is_pending {
                                    visible_clip_jobs.push((clip_idx, clip_ref.id, prio));
                                }
                            }
                        }
                    }
                }

                let top_h = rows.get(vis_start).map_or(total_h, |r| r.y0);
                if top_h > 0.0 {
                    ui.allocate_space(Vec2::new(avail_w, top_h));
                }

                for row in &rows[vis_start..vis_end] {
                    match row.kind {
                        crate::gui::ClipRowKind::Header(bucket_label, top_pad) => {
                            if top_pad > 0.0 {
                                ui.allocate_space(Vec2::new(avail_w, top_pad));
                            }
                            let (h_rect, _) =
                                ui.allocate_exact_size(Vec2::new(avail_w, 18.0), Sense::hover());
                            ui.painter().text(
                                Pos2::new(h_rect.min.x, h_rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                bucket_label,
                                FontId::proportional(12.0),
                                c.text_2,
                            );
                            ui.allocate_space(Vec2::new(avail_w, 10.0));
                        }
                        crate::gui::ClipRowKind::Cards(start, len) => {
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = gap_x;
                                ui.spacing_mut().item_spacing.y = 0.0;
                                for &clip_idx in &card_indices[start..start + len] {
                                    let Some(clip_ref) = clips.get(clip_idx) else {
                                        continue;
                                    };
                                    let cid = clip_ref.id;
                                    let meta_opt = card_meta.get(clip_idx);
                                    let shaped_title = meta_opt
                                        .map(|m| m.title.as_str())
                                        .unwrap_or(clip_ref.display_title.as_str());
                                    let subtitle_str = meta_opt
                                        .map(|m| m.subtitle.as_str())
                                        .unwrap_or(clip_ref.date_label.as_str());
                                    let duration_label = clip_ref.duration_label.as_str();
                                    let is_fav = clip_ref.favorite;

                                    ui.push_id(cid, |ui| {
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(card_w, row_h),
                                            Layout::top_down(Align::Min),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.y = card_item_spacing_y;
                                                let card_full_rect = Rect::from_min_size(
                                                    ui.cursor().min,
                                                    Vec2::new(card_w, row_h),
                                                );
                                                let (thumb_rect, thumb_resp) = ui.allocate_exact_size(
                                                    Vec2::new(card_w, thumb_h),
                                                    Sense::click(),
                                                );
                                                let card_hovered = !any_popup_open
                                                    && ui.rect_contains_pointer(card_full_rect);
                                                if thumb_resp.hovered() {
                                                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                                                }

                                                ui.painter().rect_filled(
                                                    thumb_rect,
                                                    CornerRadius::ZERO,
                                                    c.stage_bg,
                                                );

                                                if let Some(tex) = thumb_cache.get(cid) {
                                                    let [tw, th] = tex.size();
                                                    let ar = ((tw.max(1) as f32) / (th.max(1) as f32))
                                                        .clamp(0.2, 5.0);
                                                    let cw = thumb_rect.width().max(1.0);
                                                    let ch = thumb_rect.height().max(1.0);
                                                    let (dw, dh) = if cw / ch > ar {
                                                        (ch * ar, ch)
                                                    } else {
                                                        (cw, cw / ar)
                                                    };
                                                    let fit_rect = Rect::from_center_size(
                                                        thumb_rect.center(),
                                                        Vec2::new(dw, dh),
                                                    );
                                                    ui.painter().image(
                                                        tex.id(),
                                                        fit_rect,
                                                        Rect::from_min_max(
                                                            Pos2::new(0.0, 0.0),
                                                            Pos2::new(1.0, 1.0),
                                                        ),
                                                        Color32::WHITE,
                                                    );
                                                }

                                                let mut action_bar_clicked = false;
                                                if card_hovered {
                                                    let bar_h = 28.0;
                                                    let bar_rect = Rect::from_min_max(
                                                        Pos2::new(thumb_rect.min.x, thumb_rect.max.y - bar_h),
                                                        thumb_rect.max,
                                                    );
                                                    ui.painter().rect_filled(
                                                        bar_rect,
                                                        CornerRadius::ZERO,
                                                        Color32::from_rgba_unmultiplied(10, 10, 12, 232),
                                                    );
                                                    let play_r = Rect::from_min_size(
                                                        Pos2::new(bar_rect.min.x + 8.0, bar_rect.min.y),
                                                        Vec2::new(34.0, bar_h),
                                                    );
                                                    let trim_r = Rect::from_min_size(
                                                        Pos2::new(bar_rect.min.x + 44.0, bar_rect.min.y),
                                                        Vec2::new(36.0, bar_h),
                                                    );
                                                    let share_r = Rect::from_min_size(
                                                        Pos2::new(bar_rect.min.x + 82.0, bar_rect.min.y),
                                                        Vec2::new(42.0, bar_h),
                                                    );
                                                    let p_resp = ui.interact(
                                                        play_r,
                                                        Id::new(("card_play_btn", cid)),
                                                        Sense::click(),
                                                    );
                                                    let t_resp = ui.interact(
                                                        trim_r,
                                                        Id::new(("card_trim_btn", cid)),
                                                        Sense::click(),
                                                    );
                                                    let s_resp = ui.interact(
                                                        share_r,
                                                        Id::new(("card_share_btn", cid)),
                                                        Sense::click(),
                                                    );
                                                    for r in [&p_resp, &t_resp, &s_resp] {
                                                        if r.hovered() {
                                                            ctx.set_cursor_icon(CursorIcon::PointingHand);
                                                        }
                                                    }
                                                    ui.painter().text(
                                                        Pos2::new(play_r.min.x + 2.0, bar_rect.center().y),
                                                        egui::Align2::LEFT_CENTER,
                                                        "Play",
                                                        FontId::proportional(11.5),
                                                        if p_resp.hovered() { c.accent } else { c.text },
                                                    );
                                                    ui.painter().text(
                                                        Pos2::new(trim_r.min.x + 2.0, bar_rect.center().y),
                                                        egui::Align2::LEFT_CENTER,
                                                        "Trim",
                                                        FontId::proportional(11.5),
                                                        if t_resp.hovered() { c.accent } else { c.text },
                                                    );
                                                    ui.painter().text(
                                                        Pos2::new(share_r.min.x + 2.0, bar_rect.center().y),
                                                        egui::Align2::LEFT_CENTER,
                                                        "Share",
                                                        FontId::proportional(11.5),
                                                        if s_resp.hovered() { c.accent } else { c.text },
                                                    );
                                                    ui.painter().text(
                                                        Pos2::new(bar_rect.max.x - 8.0, bar_rect.center().y),
                                                        egui::Align2::RIGHT_CENTER,
                                                        duration_label,
                                                        FontId::monospace(10.5),
                                                        c.text_3,
                                                    );
                                                    if p_resp.clicked() {
                                                        open_Clip_details_id = Some(cid);
                                                        action_bar_clicked = true;
                                                    } else if t_resp.clicked() {
                                                        open_editor_direct_id = Some(cid);
                                                        action_bar_clicked = true;
                                                    } else if s_resp.clicked() {
                                                        copy_clip_id = Some(cid);
                                                        action_bar_clicked = true;
                                                    }
                                                } else {
                                                    let dur_galley = ui.painter().layout_no_wrap(
                                                        duration_label.to_string(),
                                                        FontId::monospace(10.5),
                                                        c.text,
                                                    );
                                                    let badge_w = dur_galley.size().x + 10.0;
                                                    let badge_h = 18.0;
                                                    let badge_rect = Rect::from_min_size(
                                                        Pos2::new(
                                                            thumb_rect.max.x - badge_w - 6.0,
                                                            thumb_rect.max.y - badge_h - 6.0,
                                                        ),
                                                        Vec2::new(badge_w, badge_h),
                                                    );
                                                    ui.painter().rect_filled(
                                                        badge_rect,
                                                        CornerRadius::same(2),
                                                        Color32::from_rgba_unmultiplied(10, 10, 12, 215),
                                                    );
                                                    ui.painter().galley(
                                                        Pos2::new(
                                                            badge_rect.min.x + 5.0,
                                                            badge_rect.min.y + 2.5,
                                                        ),
                                                        dur_galley,
                                                        c.text,
                                                    );
                                                }

                                                ui.painter().rect_stroke(
                                                    thumb_rect,
                                                    CornerRadius::ZERO,
                                                    Stroke::new(
                                                        1.0_f32,
                                                        if card_hovered { c.accent } else { c.border },
                                                    ), egui::StrokeKind::Middle,);

                                                if thumb_resp.clicked() && !action_bar_clicked {
                                                    open_Clip_details_id = Some(cid);
                                                }

                                                thumb_resp.context_menu(|ui| {
                                                    ui.set_min_width(150.0);
                                                    if ui.button("Clip details").clicked() {
                                                        open_Clip_details_id = Some(cid);
                                                        ui.close_menu();
                                                    }
                                                    if ui.button("Edit clip").clicked() {
                                                        open_editor_direct_id = Some(cid);
                                                        ui.close_menu();
                                                    }
                                                    let fav_lbl = if is_fav {
                                                        "Unfavorite"
                                                    } else {
                                                        "Favorite"
                                                    };
                                                    if ui.button(fav_lbl).clicked() {
                                                        toggle_fav_id = Some(cid);
                                                        ui.close_menu();
                                                    }
                                                    if ui.button("Copy clip").clicked() {
                                                        copy_clip_id = Some(cid);
                                                        ui.close_menu();
                                                    }
                                                    if ui.button("Shrink for Discord (8 MB)").clicked() {
                                                        compress_discord_id = Some(cid);
                                                        ui.close_menu();
                                                    }
                                                    if ui.button("Rename").clicked() {
                                                        start_rename_id = Some((cid, clip_ref.display_title.clone()));
                                                        ui.close_menu();
                                                    }
                                                    if ui.button("Delete").clicked() {
                                                        ask_delete_id = Some(cid);
                                                        ui.close_menu();
                                                    }
                                                });

                                                ui.add_space(8.0);

                                                if renaming_id == Some(cid) {
                                                    let edit_resp = ui.add_sized(
                                                        [card_w, 20.0],
                                                        egui::TextEdit::singleline(rename_buf)
                                                            .font(FontId::proportional(13.0)),
                                                    );
                                                    if *rename_focus {
                                                        edit_resp.request_focus();
                                                        *rename_focus = false;
                                                    }
                                                    let enter_pressed =
                                                        ui.input(|i| i.key_pressed(Key::Enter));
                                                    let esc_pressed =
                                                        ui.input(|i| i.key_pressed(Key::Escape));
                                                    if esc_pressed {
                                                        cancel_rename = true;
                                                    } else if enter_pressed || edit_resp.lost_focus() {
                                                        finish_rename_id = Some(cid);
                                                    }
                                                } else {
                                                    let title_resp = ui.add(
                                                        egui::Label::new(
                                                            RichText::new(shaped_title)
                                                                .size(13.0)
                                                                .color(c.text),
                                                        )
                                                        .truncate()
                                                        .sense(Sense::click()),
                                                    );
                                                    if title_resp.hovered() {
                                                        ctx.set_cursor_icon(CursorIcon::PointingHand);
                                                    }
                                                    if title_resp.clicked() {
                                                        open_Clip_details_id = Some(cid);
                                                    }
                                                }

                                                ui.add_space(2.0);

                                                if confirm_del_id == Some(cid) {
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 10.0;
                                                        ui.label(
                                                            RichText::new("Delete?")
                                                                .size(11.5)
                                                                .color(c.danger),
                                                        );
                                                        if text_action_link(ui, "Yes", c.danger, c.danger)
                                                            .clicked()
                                                        {
                                                            confirm_delete_id = Some(cid);
                                                        }
                                                        if text_action_link(ui, "No", c.text_2, c.text)
                                                            .clicked()
                                                        {
                                                            cancel_delete = true;
                                                        }
                                                    });
                                                } else {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(subtitle_str)
                                                                .size(11.5)
                                                                .color(c.text_3),
                                                        )
                                                        .truncate(),
                                                    );
                                                }
                                            },
                                        );
                                    });
                                }
                            });
                            ui.allocate_space(Vec2::new(avail_w, gap_y));
                        }
                    }
                }

                let rendered_end = if vis_end > vis_start {
                    rows[vis_end - 1].y1
                } else {
                    top_h
                };
                let bot_h = (total_h - rendered_end).max(0.0);
                if bot_h > 0.0 {
                    ui.allocate_space(Vec2::new(avail_w, bot_h));
                }
            });

        {
            let mut active_window_ids = HashSet::new();
            let mut batch_jobs = Vec::new();
            for &(clip_idx, cid, prio) in &visible_clip_jobs {
                active_window_ids.insert(cid);
                if self.thumb_cache.map.contains_key(&cid)
                    || self.thumb_inflight.contains(&cid)
                {
                    continue;
                }
                if let Some(&(attempts, last_fail)) = self.thumb_failed.get(&cid) {
                    if attempts >= 3 {
                        continue;
                    }
                    let backoff = match attempts {
                        1 => Duration::from_millis(500),
                        2 => Duration::from_millis(1500),
                        _ => Duration::from_millis(4000),
                    };
                    if last_fail.elapsed() < backoff {
                        continue;
                    }
                }
                if let Some(clip) = self.clips.get(clip_idx) {
                    if !clip.is_pending {
                        self.thumb_inflight.insert(cid);
                        batch_jobs.push(ThumbnailJob {
                            clip_id: clip.id,
                            video_path: clip.file_path.clone(),
                            thumb_path: clip.thumb_path.clone(),
                            duration_secs: clip.duration_secs,
                            priority: prio,
                        });
                    }
                }
            }
            if !batch_jobs.is_empty() {
                self.thumb_pool
                    .submit_progressive_batch(batch_jobs, &active_window_ids);
            }
        }

        if let Some(cid) = toggle_fav_id {
            self.toggle_clip_favorite(cid);
        }
        if let Some((cid, current_title)) = start_rename_id {
            self.renaming_clip_id = Some(cid);
            self.rename_buffer = current_title;
            self.rename_focus_requested = true;
        }
        if cancel_rename {
            self.renaming_clip_id = None;
        }
        if let Some(cid) = finish_rename_id {
            self.save_clip_rename(cid);
        }
        if let Some(cid) = compress_discord_id {
            self.trigger_clip_discord_compress(cid, ctx);
        }
        if let Some(cid) = copy_clip_id {
            if let Some(clip) = self.clips.iter().find(|c| c.id == cid) {
                match self.bridge.copy_file_to_clipboard(&clip.file_path) {
                    Ok(()) => self.show_toast(copy_clip_toast(), None),
                    Err(e) => self.show_toast(format!("Couldn't copy clip ({e}). Try again or open the folder."), None),
                }
            }
        }
        if let Some(cid) = ask_delete_id {
            self.confirm_delete_clip_id = Some(cid);
        }
        if cancel_delete {
            self.confirm_delete_clip_id = None;
        }
        if let Some(cid) = confirm_delete_id {
            self.delete_clip_to_recycle_bin(cid);
        }
        if let Some((cid, inspect)) = open_Clip_details_id
            .map(|id| (id, true))
            .or_else(|| open_editor_direct_id.map(|id| (id, false)))
        {
            if let Some(clip) = self.clips.iter().find(|c| c.id == cid).cloned() {
                self.close_editor_session();
                let dur = clip.duration_secs.max(1.0);
                let mut default_kf = Vec::new();
                let mut t = 0.0;
                while t <= dur {
                    default_kf.push((t * 100.0).round() / 100.0);
                    t += 2.0;
                }
                let mut st = EditorViewState::from_clip(&clip, default_kf);
                st.inspect_mode = inspect;
                self.editor_state = Some(st);
                self.navigate_to(ViewTab::Editor);
                self.request_editor_preview_frame(cid, clip.file_path, 0, ctx);
            }
        }
    }

    pub(crate) fn render_search_box(&mut self, ui: &mut egui::Ui, c: ThemeColors) {
        let search_w = 240.0f32.min(ui.available_width().max(130.0));
        let (rect, _) = ui.allocate_exact_size(Vec2::new(search_w, 28.0), Sense::hover());
        ui.painter()
            .rect_filled(rect, CornerRadius::same(2), c.surface);
        let mut child = ui.new_child(
            UiBuilder::new()
                .max_rect(rect.shrink2(Vec2::new(10.0, 2.0)))
                .layout(Layout::left_to_right(Align::Center)),
        );
        let resp = child.add(
            egui::TextEdit::singleline(&mut self.search)
                .hint_text(
                    RichText::new("search clips, maps, weapons...")
                        .size(12.0)
                        .color(c.text_3),
                )
                .font(FontId::proportional(12.0))
                .frame(false)
                .desired_width(search_w - 20.0),
        );
        if self.search_focus_requested {
            resp.request_focus();
            self.search_focus_requested = false;
        }
        if resp.changed() {
            self.filters_dirty = true;
        }
        let stroke_col = if resp.has_focus() {
            c.accent
        } else {
            c.border
        };
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(2),
            Stroke::new(1.0_f32, stroke_col), egui::StrokeKind::Middle,);
    }
}