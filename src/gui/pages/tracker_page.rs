#![allow(dead_code, unused_imports)]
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

#[derive(Clone, Debug, Default)]
pub(crate) struct MatchRecordModalState {
    pub(crate) open: bool,
    pub(crate) editing_match_id: Option<String>,
    pub(crate) game: String,
    pub(crate) map: String,
    pub(crate) mode: String,
    pub(crate) hero_or_team: String,
    pub(crate) favorite_weapon: String,
    pub(crate) kills_str: String,
    pub(crate) deaths_str: String,
    pub(crate) assists_str: String,
    pub(crate) headshots_str: String,
    pub(crate) bodyshots_str: String,
    pub(crate) legshots_str: String,
    pub(crate) aces_str: String,
    pub(crate) clutches_str: String,
    pub(crate) multikills_str: String,
    pub(crate) goals_str: String,
    pub(crate) saves_str: String,
    pub(crate) score_for_str: String,
    pub(crate) score_against_str: String,
    pub(crate) won_choice: usize,
}

fn is_cs2_side_token(s: &str) -> bool {
    let t = s.trim();
    t.eq_ignore_ascii_case("ct") || t.eq_ignore_ascii_case("t")
}

impl ClotchGuiApp {
    pub(crate) fn render_match_record_modal(
        &mut self,
        ui: &mut egui::Ui,
        c: ThemeColors,
        trigger_refresh: &mut bool,
    ) {
        let mut close_modal = false;
        let mut save_modal = false;

        egui::Frame::none()
            .fill(c.surface)
            .stroke(Stroke::new(1.0_f32, c.border_strong))
            .rounding(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(16, 14))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(if self.match_modal.editing_match_id.is_some() {
                            "Edit match"
                        } else {
                            "Add match"
                        })
                        .size(14.0)
                        .strong()
                        .color(c.text),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if draw_ghost_button(ui, "Close", false, c).clicked() {
                            close_modal = true;
                        }
                    });
                });
                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    ui.spacing_mut().item_spacing.y = 8.0;

                    ui.label(RichText::new("Game:").size(12.0).color(c.text_2));
                    ui.add_sized(
                        [120.0, 24.0],
                        egui::TextEdit::singleline(&mut self.match_modal.game)
                            .hint_text("Valorant / CS2 / RL"),
                    );

                    ui.label(RichText::new("Map:").size(12.0).color(c.text_2));
                    ui.add_sized(
                        [110.0, 24.0],
                        egui::TextEdit::singleline(&mut self.match_modal.map)
                            .hint_text("Ascent / Mirage"),
                    );

                    let role_lbl = role_column_label_for_game(&self.match_modal.game);
                    ui.label(RichText::new(format!("{role_lbl}:")).size(12.0).color(c.text_2));
                    ui.add_sized(
                        [110.0, 24.0],
                        egui::TextEdit::singleline(&mut self.match_modal.hero_or_team)
                            .hint_text("Jett / CT / Octane"),
                    );

                    ui.label(RichText::new("Weapon:").size(12.0).color(c.text_2));
                    ui.add_sized(
                        [110.0, 24.0],
                        egui::TextEdit::singleline(&mut self.match_modal.favorite_weapon)
                            .hint_text("Vandal / AWP"),
                    );
                });

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    for (lbl, buf) in [
                        ("Kills:", &mut self.match_modal.kills_str),
                        ("Deaths:", &mut self.match_modal.deaths_str),
                        ("Assists:", &mut self.match_modal.assists_str),
                        ("Headshots:", &mut self.match_modal.headshots_str),
                        ("Bodyshots:", &mut self.match_modal.bodyshots_str),
                        ("Legshots:", &mut self.match_modal.legshots_str),
                        ("Clutches:", &mut self.match_modal.clutches_str),
                        ("Aces:", &mut self.match_modal.aces_str),
                        ("Goals:", &mut self.match_modal.goals_str),
                        ("Saves:", &mut self.match_modal.saves_str),
                    ] {
                        ui.label(RichText::new(lbl).size(12.0).color(c.text_2));
                        ui.add_sized([46.0, 24.0], egui::TextEdit::singleline(buf));
                    }
                });

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    ui.label(RichText::new("Your score:").size(12.0).color(c.text_2));
                    ui.add_sized(
                        [46.0, 24.0],
                        egui::TextEdit::singleline(&mut self.match_modal.score_for_str),
                    );
                    ui.label(RichText::new("Enemy score:").size(12.0).color(c.text_2));
                    ui.add_sized(
                        [46.0, 24.0],
                        egui::TextEdit::singleline(&mut self.match_modal.score_against_str),
                    );
                    ui.label(RichText::new("Result:").size(12.0).color(c.text_2));
                    for (idx, txt) in [(0usize, "Auto"), (1usize, "Win"), (2usize, "Loss")] {
                        if draw_ghost_button(ui, txt, self.match_modal.won_choice == idx, c)
                            .clicked()
                        {
                            self.match_modal.won_choice = idx;
                        }
                    }
                    if draw_primary_button(ui, "Save match", true, c).clicked() {
                        save_modal = true;
                    }
                });
            });

        if close_modal {
            self.match_modal.open = false;
        }
        if save_modal {
            let game_clean = self.match_modal.game.trim().to_lowercase();
            if game_clean.is_empty() {
                self.show_toast("Enter a game name first.", None);
                return;
            }
            let p_u32 = |s: &str| s.trim().parse::<u32>().unwrap_or(0);
            let p_opt_u32 = |s: &str| {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    t.parse::<u32>().ok()
                }
            };
            let p_opt_str = |s: &str| {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            };
            let p_i64 = |s: &str| s.trim().parse::<i64>().ok();
            let rec = MatchStatsRecord {
                match_id: self
                    .match_modal
                    .editing_match_id
                    .clone()
                    .unwrap_or_default(),
                game: game_clean.clone(),
                map: if self.match_modal.map.trim().is_empty() {
                    "Standard".to_string()
                } else {
                    self.match_modal.map.trim().to_string()
                },
                mode: crate::stats::models::normalize_game_mode(
                    &game_clean,
                    &self.match_modal.mode,
                ),
                hero_or_team: p_opt_str(&self.match_modal.hero_or_team),
                started_at_ms: 0,
                ended_at_ms: 0,
                duration_secs: 1800,
                kills: p_u32(&self.match_modal.kills_str),
                deaths: p_u32(&self.match_modal.deaths_str),
                assists: p_u32(&self.match_modal.assists_str),
                headshots: p_u32(&self.match_modal.headshots_str),
                bodyshots: p_opt_u32(&self.match_modal.bodyshots_str),
                legshots: p_opt_u32(&self.match_modal.legshots_str),
                damage_dealt: None,
                combat_score: None,
                shots_fired: None,
                favorite_weapon: p_opt_str(&self.match_modal.favorite_weapon),
                player_identity: None,
                rank_or_tier: None,
                multikills: p_u32(&self.match_modal.multikills_str),
                aces: p_u32(&self.match_modal.aces_str),
                clutches: p_u32(&self.match_modal.clutches_str),
                mvps: 0,
                goals: p_u32(&self.match_modal.goals_str),
                goals_conceded: 0,
                saves: p_u32(&self.match_modal.saves_str),
                objectives: 0,
                won: match self.match_modal.won_choice {
                    1 => Some(true),
                    2 => Some(false),
                    _ => None,
                },
                score_for: p_i64(&self.match_modal.score_for_str),
                score_against: p_i64(&self.match_modal.score_against_str),
                kd_ratio: 0.0,
                headshot_kill_pct: None,
                rounds_played: None,
                score_kind: crate::stats::models::ScoreKind::Unknown,
                acs: None,
                acs_source: crate::stats::models::AcsSource::Unavailable,
            };
            if self.bridge.save_custom_match_stats(rec).is_ok() {
                self.match_modal.open = false;
                *trigger_refresh = true;
                self.show_toast("Match saved", None);
            }
        }
    }

    pub(crate) fn render_tracker_telemetry_view(
        &self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        c: ThemeColors,
        edit_match_rec: &mut Option<MatchStatsRecord>,
        delete_match_id: &mut Option<String>,
        toggle_expand_match: &mut Option<String>,
        open_clip_id_from_match: &mut Option<u64>,
    ) {
        let g_filter_opt = if self.stats_game_filter == "All" || self.stats_game_filter.is_empty() {
            None
        } else {
            Some(self.stats_game_filter.as_str())
        };
        let clip_breakdown = self.cached_clip_stats.clone();
        let sum = &self.stats_summary;

        let latest_rank = sum.recent_matches.iter().find_map(|m| {
            let r = m.rank_or_tier.as_deref().unwrap_or("").trim();
            if !r.is_empty() {
                Some(r.to_string())
            } else {
                None
            }
        });

        let primary_name = if let Some(gf) = g_filter_opt {
            crate::core::identity::resolve_identity_for_game(gf, &self.local_identities)
        } else {
            None
        }
        .or_else(|| {
            sum.recent_matches.iter().find_map(|m| {
                let id = m.player_identity.as_deref().unwrap_or("").trim();
                if !id.is_empty() {
                    Some(id.to_string())
                } else {
                    None
                }
            })
        })
        .or_else(|| self.local_identities.first().map(|i| i.display_id.clone()))
        .unwrap_or_else(|| "You".to_string());

        egui::Frame::none()
            .fill(c.surface)
            .stroke(Stroke::new(1.0_f32, c.border))
            .rounding(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(16, 11))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let shaped_primary = shape_arabic_for_egui(&primary_name);
                    ui.label(
                        RichText::new(shaped_primary)
                            .size(15.0)
                            .strong()
                            .color(c.text),
                    );

                    if let Some(ref rank_str) = latest_rank {
                        egui::Frame::none()
                            .fill(c.surface_2)
                            .stroke(Stroke::new(1.0_f32, c.border))
                            .rounding(CornerRadius::same(4))
                            .inner_margin(Margin::symmetric(7, 2))
                            .show(ui, |ui| {
                                ui.label(RichText::new(rank_str).size(11.5).color(c.text_2));
                            });
                    }

                    if !self.local_identities.is_empty() {
                        ui.label(RichText::new("·").size(13.0).color(c.text_3));
                        for id in &self.local_identities {
                            let shaped_id = shape_arabic_for_egui(&id.display_id);
                            ui.label(
                                RichText::new(format!("{}: {}", id.launcher, shaped_id))
                                    .size(11.5)
                                    .color(c.text_2),
                            );
                        }
                    }

                    if let Some(ref live) = self.live_game_state {
                        if !live.active_game.is_empty() && live.phase != "IDLE" {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let g_title = pretty_game_title(&live.active_game);
                                let score_txt = match (live.score_for, live.score_against) {
                                    (Some(sf), Some(sa)) => format!(" {sf}:{sa}"),
                                    _ => String::new(),
                                };
                                ui.label(
                                    RichText::new(format!(
                                        "Live · {g_title}{} · {}/{}/{}",
                                        score_txt, live.kills, live.deaths, live.assists
                                    ))
                                    .size(11.5)
                                    .color(c.text_2),
                                );
                            });
                        }
                    }
                });
            });

        ui.add_space(12.0);

        let is_all_games = g_filter_opt.is_none();
        let is_cs2_selected = g_filter_opt
            .map(|g| g.eq_ignore_ascii_case("cs2") || g.eq_ignore_ascii_case("counter-strike 2"))
            .unwrap_or(false);

        let role_label = if is_all_games {
            let has_hero_game = sum
                .per_game
                .iter()
                .any(|(g, st)| st.matches_played > 0 && !g.eq_ignore_ascii_case("cs2"));
            if has_hero_game {
                "Top pick"
            } else {
                "Main role"
            }
        } else if is_cs2_selected {
            "Top weapon"
        } else {
            "Top pick"
        };

        let cache_key = (
            sum.generated_at_ms,
            sum.total_matches,
            self.stats_game_filter.clone(),
        );
        let cache_id = egui::Id::new("clotch_cached_agent_table");
        let cached_opt = ui.ctx().data(|d| {
            d.get_temp::<((u64, u32, String), Vec<(String, u32, u32, u32, u32, u32, u64, u64)>)>(
                cache_id,
            )
        });
        let agent_table: Vec<(String, u32, u32, u32, u32, u32, u64, u64)> = match cached_opt {
            Some((k, rows)) if k == cache_key => rows,
            _ => {
                let mut rows: Vec<(String, u32, u32, u32, u32, u32, u64, u64)> = Vec::new();
                let mut agent_map: HashMap<String, (u32, u32, u32, u32, u32, u64, u64)> =
                    HashMap::new();
                let has_real_agents_in_recent = sum.recent_matches.iter().any(|m| {
                    let h = m.hero_or_team.as_deref().unwrap_or("").trim();
                    !h.is_empty()
                        && !h.eq_ignore_ascii_case("flex")
                        && !h.eq_ignore_ascii_case("player")
                        && !h.eq_ignore_ascii_case("unassigned")
                        && !is_cs2_side_token(h)
                });
                for m in &sum.recent_matches {
                    let h_clean = m.hero_or_team.as_deref().unwrap_or("").trim();
                    let allow_side_token = !has_real_agents_in_recent && is_cs2_selected;
                    if !h_clean.is_empty()
                        && !h_clean.eq_ignore_ascii_case("flex")
                        && !h_clean.eq_ignore_ascii_case("player")
                        && !h_clean.eq_ignore_ascii_case("unassigned")
                        && (allow_side_token || !is_cs2_side_token(h_clean))
                    {
                        let e = agent_map
                            .entry(h_clean.to_string())
                            .or_insert((0, 0, 0, 0, 0, 0, 0));
                        e.0 += 1;
                        if m.won == Some(true) {
                            e.1 += 1;
                        } else if m.won == Some(false) {
                            e.2 += 1;
                        }
                        e.3 += m.kills;
                        e.4 += m.deaths;
                        if crate::stats::models::game_stats_capabilities(&m.game).has_combat_score {
                            e.5 += m
                                .acs
                                .filter(|v| v.is_finite() && *v > 0.0)
                                .map_or(0, |v| v.round() as u64);
                        }
                        e.6 = e.6.max(m.ended_at_ms);
                    }
                }
                for (name, (matches, wins, losses, k, d, acs_sum, last_ms)) in agent_map {
                    rows.push((name, matches, wins, losses, k, d, acs_sum, last_ms));
                }
                rows.sort_by(|a, b| {
                    b.1.cmp(&a.1)
                        .then_with(|| b.7.cmp(&a.7))
                        .then_with(|| b.2.cmp(&a.2))
                        .then_with(|| a.0.cmp(&b.0))
                });
                ui.ctx()
                    .data_mut(|d| d.insert_temp(cache_id, (cache_key, rows.clone())));
                rows
            }
        };

        let fav_weap = sum
            .favorite_weapon
            .as_deref()
            .filter(|s| {
                !s.is_empty()
                    && !s.eq_ignore_ascii_case("standard loadout")
                    && !s.eq_ignore_ascii_case("primary loadout")
                    && !s.eq_ignore_ascii_case("vandal / phantom")
                    && !s.eq_ignore_ascii_case("ak-47 / m4a1-s")
            })
            .unwrap_or("N/A")
            .to_string();

        let top_hero = if is_cs2_selected && fav_weap != "N/A" {
            fav_weap.clone()
        } else {
            agent_table
                .first()
                .map(|a| a.0.clone())
                .filter(|s| !s.is_empty() && !is_cs2_side_token(s))
                .unwrap_or_else(|| {
                    sum.favorite_hero_or_team
                        .as_deref()
                        .filter(|s| {
                            !s.is_empty()
                                && !s.eq_ignore_ascii_case("flex")
                                && !s.eq_ignore_ascii_case("unassigned")
                                && !is_cs2_side_token(s)
                        })
                        .unwrap_or_else(|| if fav_weap != "N/A" { &fav_weap } else { "N/A" })
                        .to_string()
                })
        };

        let fav_map = sum
            .favorite_map
            .as_deref()
            .filter(|s| !s.is_empty() && !s.to_lowercase().contains("skirmish"))
            .or_else(|| {
                clip_breakdown
                    .per_map
                    .iter()
                    .filter(|(m, _)| !m.to_lowercase().contains("skirmish"))
                    .max_by_key(|(_, c)| *c)
                    .map(|(m, _)| m.as_str())
            })
            .unwrap_or("N/A")
            .to_string();

        let active_genre = if is_all_games {
            sum.per_game
                .iter()
                .max_by_key(|(_, st)| st.matches_played)
                .map(|(g, _)| crate::games::definitions::genre_for_game(g))
                .unwrap_or(clip_breakdown.genre)
        } else {
            crate::games::definitions::genre_for_game(&self.stats_game_filter)
        };
        let is_sports_game = matches!(
            active_genre,
            crate::games::definitions::GameGenreTemplate::Sports
        ) || (sum.total_goals > sum.total_kills && sum.total_goals > 0);
        let is_moba_game = matches!(
            active_genre,
            crate::games::definitions::GameGenreTemplate::Moba
        );
        let is_rpg_game = matches!(
            active_genre,
            crate::games::definitions::GameGenreTemplate::Rpg
        );

        let desc_val = |id: &str| -> u32 {
            clip_breakdown
                .descriptors
                .iter()
                .find(|d| d.id == id)
                .map(|d| d.value.round().max(0.0) as u32)
                .unwrap_or(0)
        };
        let (
            eff_kills,
            eff_clutches,
            eff_aces,
            eff_multikills,
            eff_goals,
            eff_saves,
            eff_objectives,
        ) = if sum.total_matches > 0 {
            (
                sum.total_kills,
                sum.total_clutches,
                sum.total_aces,
                sum.total_multikills,
                sum.total_goals,
                sum.total_saves,
                sum.total_objectives,
            )
        } else {
            (
                desc_val("kills")
                    .max(desc_val("takedowns"))
                    .max(desc_val("eliminations")),
                desc_val("clutches").max(desc_val("squad_wipes")),
                desc_val("aces")
                    .max(desc_val("pentakills"))
                    .max(desc_val("hat_tricks")),
                desc_val("multikills"),
                desc_val("goals"),
                desc_val("saves"),
                desc_val("objectives"),
            )
        };

        let hours_played = (sum.total_duration_secs as f64 / 3600.0).max(0.0);
        let avail_w = ui.available_width();
        let cols = if avail_w >= 860.0 {
            4usize
        } else if avail_w >= 500.0 {
            2usize
        } else {
            1usize
        };
        let gap = 12.0;
        let card_w = ((avail_w - gap * ((cols - 1) as f32)) / (cols as f32)).max(150.0);

        let kpi_hs_main = if is_cs2_selected || sum.headshot_pct.is_none() {
            sum.headshot_kill_pct.or(sum.headshot_pct).unwrap_or(0.0)
        } else {
            sum.headshot_pct.or(sum.headshot_kill_pct).unwrap_or(0.0)
        };
        let kpi_hs_sub = if let (Some(hs_p), Some(body_p)) = (sum.headshot_pct, sum.bodyshot_pct) {
            format!("Head {hs_p:.0}% · Body {body_p:.0}%")
        } else if sum.total_headshots > 0 {
            format!("{} headshots", sum.total_headshots)
        } else {
            format!("Top weapon: {fav_weap}")
        };

        let kpi_cards: Vec<(&str, String, String)> = if sum.total_matches == 0 {
            vec![
                (
                    "Your clips",
                    format!("{}", clip_breakdown.total_clips),
                    format!(
                        "{:.1} min recorded",
                        clip_breakdown.total_duration_secs / 60.0
                    ),
                ),
                (
                    "Clip kills",
                    format!("{}", eff_kills.max(eff_goals)),
                    "from your saved clips".to_string(),
                ),
                (
                    "Highlights",
                    format!("{eff_aces} Aces · {eff_clutches} Clutches"),
                    format!("{eff_multikills} Multikills"),
                ),
                ("Top map", fav_map.clone(), "from your clips".to_string()),
            ]
        } else if is_sports_game {
            vec![
                (
                    "Win rate",
                    format!("{:.1}%", sum.win_rate_pct),
                    format!(
                        "{}W, {}L ({} matches)",
                        sum.wins, sum.losses, sum.total_matches
                    ),
                ),
                (
                    "Goals & assists",
                    format!("{eff_goals} G / {} A", sum.total_assists),
                    format!("Allowed: {} · {:.1}h", sum.total_goals_conceded, hours_played),
                ),
                (
                    "Saves & hat tricks",
                    format!("{eff_saves} Saves"),
                    format!("{eff_aces} Hat tricks · {} clips", clip_breakdown.total_clips),
                ),
                (
                    role_label,
                    top_hero.clone(),
                    format!("Map: {fav_map}"),
                ),
            ]
        } else if is_moba_game {
            let kda = ((eff_kills + sum.total_assists) as f64)
                / (sum.total_deaths.max(1) as f64);
            vec![
                (
                    "Win rate",
                    format!("{:.1}%", sum.win_rate_pct),
                    format!(
                        "{}W, {}L ({} matches)",
                        sum.wins, sum.losses, sum.total_matches
                    ),
                ),
                (
                    "KDA",
                    format!("{kda:.2}"),
                    format!(
                        "{} / {} / {}",
                        eff_kills, sum.total_deaths, sum.total_assists
                    ),
                ),
                (
                    "Objectives",
                    format!("{eff_objectives}"),
                    format!("{eff_aces} Pentakills · {eff_multikills} Multikills"),
                ),
                (
                    role_label,
                    top_hero.clone(),
                    format!("{} clips", clip_breakdown.total_clips),
                ),
            ]
        } else if is_rpg_game {
            vec![
                (
                    "Sessions",
                    format!("{}", sum.total_matches),
                    format!("{:.1}h played", hours_played),
                ),
                (
                    "Kills",
                    format!("{eff_kills}"),
                    format!("Deaths: {} · {:.2} KD", sum.total_deaths, sum.overall_kd),
                ),
                (
                    "Objectives",
                    format!("{eff_objectives}"),
                    format!("{} clips", clip_breakdown.total_clips),
                ),
                (
                    role_label,
                    if top_hero != "N/A" {
                        top_hero.clone()
                    } else {
                        fav_weap.clone()
                    },
                    format!("Map: {fav_map}"),
                ),
            ]
        } else {
            let header_acs = crate::stats::models::format_acs_aggregate(
                Some(self.stats_game_filter.as_str()),
                &sum.acs_aggregate,
            );
            let acs_part = if header_acs.visible && header_acs.text != "N/A" {
                format!("{} ACS · ", header_acs.text)
            } else {
                String::new()
            };
            let fourth_main = if top_hero != "N/A" {
                top_hero.clone()
            } else {
                format!("{eff_aces} Aces · {eff_clutches} Clutches")
            };
            let fourth_sub = if top_hero != "N/A" {
                format!(
                    "{eff_aces} Aces · {eff_clutches} Clutches · {} Clips",
                    clip_breakdown.total_clips
                )
            } else {
                format!(
                    "{eff_multikills} Multikills · {} Clips",
                    clip_breakdown.total_clips
                )
            };
            vec![
                (
                    "Win rate",
                    format!("{:.1}%", sum.win_rate_pct),
                    format!(
                        "{}W, {}L · {} matches · {:.1}h",
                        sum.wins, sum.losses, sum.total_matches, hours_played
                    ),
                ),
                (
                    "K/D",
                    format!("{:.2}", sum.overall_kd),
                    format!(
                        "{} K · {} D · {} A",
                        eff_kills, sum.total_deaths, sum.total_assists
                    ),
                ),
                (
                    "Headshot %",
                    format!("{kpi_hs_main:.1}%"),
                    format!("{acs_part}{kpi_hs_sub}"),
                ),
                (
                    if top_hero != "N/A" {
                        role_label
                    } else {
                        "Highlights"
                    },
                    fourth_main,
                    fourth_sub,
                ),
            ]
        };

        for chunk in kpi_cards.chunks(cols) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for (title, main_val, sub_val) in chunk {
                    let (rect, _) =
                        ui.allocate_exact_size(Vec2::new(card_w, 80.0), Sense::hover());
                    let p = ui.painter();
                    p.rect(
                        rect,
                        CornerRadius::same(6),
                        c.surface,
                        Stroke::new(1.0_f32, c.border), egui::StrokeKind::Middle,);
                    p.text(
                        Pos2::new(rect.min.x + 14.0, rect.min.y + 18.0),
                        egui::Align2::LEFT_CENTER,
                        *title,
                        FontId::proportional(11.0),
                        c.text_3,
                    );
                    p.text(
                        Pos2::new(rect.min.x + 14.0, rect.min.y + 42.0),
                        egui::Align2::LEFT_CENTER,
                        main_val,
                        FontId::proportional(19.5),
                        c.text,
                    );
                    p.text(
                        Pos2::new(rect.min.x + 14.0, rect.min.y + 63.0),
                        egui::Align2::LEFT_CENTER,
                        sub_val,
                        FontId::proportional(11.0),
                        c.text_2,
                    );
                }
            });
            ui.add_space(10.0);
        }

        ui.add_space(14.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Recent matches")
                    .size(14.0)
                    .strong()
                    .color(c.text),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!("{}", sum.recent_matches.len()))
                    .size(12.0)
                    .color(c.text_3),
            );
        });
        ui.add_space(8.0);

        if sum.recent_matches.is_empty() {
            egui::Frame::none()
                .fill(c.surface)
                .stroke(Stroke::new(1.0_f32, c.border))
                .rounding(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(18, 20))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("no matches logged for this filter yet")
                            .size(13.0)
                            .color(c.text_2),
                    );
                });
            return;
        }

        for rec in &sum.recent_matches {
            let is_expanded = self.expanded_match_id.as_deref() == Some(rec.match_id.as_str());
            let eff_dur_ms = (rec.duration_secs.clamp(120, 5400)) * 1000;
            let eff_start_ms = if rec.started_at_ms > 0 && rec.started_at_ms < rec.ended_at_ms {
                rec.started_at_ms
            } else {
                rec.ended_at_ms.saturating_sub(eff_dur_ms)
            };
            let start_win = eff_start_ms.saturating_sub(60_000);
            let end_win = rec.ended_at_ms.saturating_add(90_000);

            let linked_clips: Vec<&ClipItem> = self
                .clips
                .iter()
                .filter(|cl| {
                    let same_game = cl.game.eq_ignore_ascii_case(&rec.game)
                        || pretty_game_title(&cl.game)
                            .eq_ignore_ascii_case(&pretty_game_title(&rec.game));
                    if !same_game {
                        return false;
                    }
                    let clip_ms = cl.mtime_secs.saturating_mul(1000);
                    if clip_ms < start_win || clip_ms > end_win {
                        return false;
                    }
                    let my_dist = clip_ms.abs_diff(rec.ended_at_ms);
                    !sum.recent_matches.iter().any(|other| {
                        other.match_id != rec.match_id
                            && other.game.eq_ignore_ascii_case(&rec.game)
                            && clip_ms.abs_diff(other.ended_at_ms) < my_dist
                    })
                })
                .collect();

            let (res_txt, bar_col, score_col) = match rec.won {
                Some(true) => ("Win", c.success, c.success),
                Some(false) => ("Loss", c.danger, c.danger),
                None => ("Match", c.border_strong, c.text_2),
            };

            egui::Frame::none()
                .fill(c.surface)
                .stroke(Stroke::new(
                    1.0_f32,
                    if is_expanded {
                        c.border_strong
                    } else {
                        c.border
                    },
                ))
                .rounding(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(14, 9))
                .show(ui, |ui| {
                    let mode_norm =
                        crate::stats::models::normalize_game_mode(&rec.game, &rec.mode);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        let (bar_r, _) =
                            ui.allocate_exact_size(Vec2::new(3.0, 22.0), Sense::hover());
                        ui.painter()
                            .rect_filled(bar_r, CornerRadius::same(2), bar_col);

                        let score_str = match (rec.score_for, rec.score_against) {
                            (Some(sf), Some(sa)) if sf > 0 || sa > 0 => format!("{sf}:{sa}"),
                            _ => res_txt.to_string(),
                        };
                        ui.add_sized(
                            [44.0, 20.0],
                            egui::Label::new(
                                RichText::new(score_str)
                                    .size(12.5)
                                    .strong()
                                    .color(score_col),
                            ),
                        );

                        let g_pretty = pretty_game_title(&rec.game);
                        let map_display = if rec.map.trim().is_empty() {
                            "Standard"
                        } else {
                            rec.map.trim()
                        };
                        let row_title = if !mode_norm.is_empty()
                            && !mode_norm.eq_ignore_ascii_case(map_display)
                        {
                            format!("{g_pretty} · {map_display} · {mode_norm}")
                        } else {
                            format!("{g_pretty} · {map_display}")
                        };
                        let map_click = ui.add(
                            egui::Label::new(
                                RichText::new(row_title)
                                    .size(13.0)
                                    .strong()
                                    .color(c.text),
                            )
                            .sense(Sense::click()),
                        );
                        if map_click.hovered() {
                            ctx.set_cursor_icon(CursorIcon::PointingHand);
                        }
                        if map_click.clicked() {
                            *toggle_expand_match = Some(rec.match_id.clone());
                        }

                        let mut meta_parts: Vec<String> = Vec::new();
                        if let Some(hero) = rec.hero_or_team.as_deref().filter(|h| {
                            !h.is_empty()
                                && !h.eq_ignore_ascii_case("agent")
                                && !h.eq_ignore_ascii_case("flex")
                                && !is_cs2_side_token(h)
                        }) {
                            meta_parts.push(hero.to_string());
                        }
                        if let Some(weap) = rec
                            .favorite_weapon
                            .as_deref()
                            .filter(|w| !w.is_empty() && !w.eq_ignore_ascii_case("standard loadout"))
                        {
                            meta_parts.push(weap.to_string());
                        }
                        if !linked_clips.is_empty() {
                            meta_parts.push(format!("{} clips", linked_clips.len()));
                        }
                        if !meta_parts.is_empty() {
                            ui.label(
                                RichText::new(meta_parts.join(" · "))
                                    .size(11.5)
                                    .color(c.text_2),
                            );
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            if draw_ghost_button(
                                ui,
                                if is_expanded { "Hide" } else { "Details" },
                                is_expanded,
                                c,
                            )
                            .clicked()
                            {
                                *toggle_expand_match = Some(rec.match_id.clone());
                            }

                            let hs_str =
                                if let (Some(rec_bs), Some(rec_ls)) = (rec.bodyshots, rec.legshots)
                                {
                                    let tot_hits = rec.headshots + rec_bs + rec_ls;
                                    if tot_hits > 0 {
                                        let hs_p = (rec.headshots as f64 / tot_hits as f64) * 100.0;
                                        format!(" · {hs_p:.0}% HS")
                                    } else {
                                        String::new()
                                    }
                                } else if let Some(hs_k) = rec.headshot_kill_pct.filter(|&v| v > 0.0)
                                {
                                    format!(" · {hs_k:.0}% HS")
                                } else {
                                    String::new()
                                };
                            let formatted_row_acs = crate::stats::models::format_acs_for_match(
                                &rec.game,
                                rec.acs,
                                rec.acs_source,
                            );
                            let acs_str = if formatted_row_acs.visible {
                                format!(" · {} ACS", formatted_row_acs.text)
                            } else {
                                String::new()
                            };
                            let hl_str = if rec.aces > 0 && rec.clutches > 0 {
                                format!(" · {}A {}C", rec.aces, rec.clutches)
                            } else if rec.aces > 0 {
                                format!(" · {} Ace", rec.aces)
                            } else if rec.clutches > 0 {
                                format!(" · {} Clutch", rec.clutches)
                            } else {
                                String::new()
                            };

                            let is_row_sports =
                                crate::stats::models::is_sports_or_football_game(&rec.game);
                            let metrics_str = if is_row_sports {
                                format!(
                                    "{} G · {} S · {} A",
                                    rec.goals, rec.saves, rec.assists
                                )
                            } else {
                                format!(
                                    "{} / {} / {}   {:.2} KD{}{}{}",
                                    rec.kills,
                                    rec.deaths,
                                    rec.assists,
                                    rec.kd_ratio,
                                    acs_str,
                                    hs_str,
                                    hl_str
                                )
                            };
                            ui.label(
                                RichText::new(metrics_str)
                                    .font(FontId::monospace(11.5))
                                    .color(c.text),
                            );
                        });
                    });

                    if is_expanded {
                        ui.add_space(10.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 16.0;
                            let disp_mode = if mode_norm.is_empty() {
                                "N/A"
                            } else {
                                mode_norm.as_str()
                            };
                            ui.label(
                                RichText::new(format!("Mode: {disp_mode}"))
                                    .size(12.0)
                                    .color(c.text_2),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "Length: {}m {}s",
                                    rec.duration_secs / 60,
                                    rec.duration_secs % 60
                                ))
                                .size(12.0)
                                .color(c.text_2),
                            );
                            if let Some(pid) =
                                rec.player_identity.as_deref().filter(|s| !s.is_empty())
                            {
                                let shaped_pid = shape_arabic_for_egui(pid);
                                ui.label(
                                    RichText::new(format!("Account: {shaped_pid}"))
                                        .size(12.0)
                                        .color(c.text_2),
                                );
                            }
                            if let Some(rank) =
                                rec.rank_or_tier.as_deref().filter(|r| !r.is_empty())
                            {
                                ui.label(
                                    RichText::new(format!("Rank: {rank}"))
                                        .size(12.0)
                                        .color(c.text_2),
                                );
                            }
                            if let Some(dmg) = rec.damage_dealt.filter(|&d| d > 0) {
                                ui.label(
                                    RichText::new(format!("Damage: {dmg}"))
                                        .size(12.0)
                                        .color(c.text_2),
                                );
                            }
                            if let (Some(rec_bs), Some(rec_ls)) = (rec.bodyshots, rec.legshots) {
                                let tot_hits = rec.headshots + rec_bs + rec_ls;
                                if tot_hits > 0 {
                                    ui.label(
                                        RichText::new(format!(
                                            "Hits: {} Head · {} Body · {} Legs",
                                            rec.headshots, rec_bs, rec_ls
                                        ))
                                        .size(12.0)
                                        .color(c.text_2),
                                    );
                                }
                            } else if rec.headshots > 0 {
                                ui.label(
                                    RichText::new(format!("Headshots: {}", rec.headshots))
                                        .size(12.0)
                                        .color(c.text_2),
                                );
                            }

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                if draw_ghost_button(ui, "Delete", false, c).clicked() {
                                    *delete_match_id = Some(rec.match_id.clone());
                                }
                                if draw_ghost_button(ui, "Edit", false, c).clicked() {
                                    *edit_match_rec = Some(rec.clone());
                                }
                            });
                        });

                        if !linked_clips.is_empty() {
                            ui.add_space(8.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                for cl in linked_clips {
                                    let shaped_cl = shape_arabic_for_egui(&cl.display_title);
                                    if draw_ghost_button(
                                        ui,
                                        &format!("Play: {} ({})", shaped_cl, cl.duration_label),
                                        false,
                                        c,
                                    )
                                    .clicked()
                                    {
                                        *open_clip_id_from_match = Some(cl.id);
                                    }
                                }
                            });
                        }
                    }
                });
            ui.add_space(6.0);
        }
    }
}

pub(crate) fn check_riot_lockfile_exists() -> bool {
    let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") else {
        return false;
    };
    let p = PathBuf::from(local_appdata).join("Riot Games/Riot Client/Config/lockfile");
    p.is_file()
}