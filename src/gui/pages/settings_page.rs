#![allow(dead_code, unused_imports)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppearancePreference {
    System,
    Light,
    Dark,
}

impl AppearancePreference {
    pub fn from_config_str(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }

    pub fn as_config_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

impl ClotchGuiApp {
    pub(crate) fn render_settings_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, c: ThemeColors) {
        if self.settings_needs_refresh {
            self.spawn_background_settings_refresh(ctx);
        }
        let cfg = self.bridge.recorder_config();
        let mut go_back_clicked = false;
        ui.horizontal(|ui| {
            if self.can_navigate_back() {
                if draw_ghost_button(ui, "← Back", false, c).clicked() {
                    go_back_clicked = true;
                }
                ui.add_space(8.0);
            }
            ui.label(
                RichText::new("Settings")
                    .size(19.0)
                    .strong()
                    .color(c.text),
            );
        });
        if go_back_clicked {
            let _ = self.navigate_back();
            return;
        }
        ui.add_space(12.0);

        ScrollArea::vertical()
            .id_salt("settings_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                centered_content(ui, |ui, layout_plan| {
                    let settings_w = layout_plan.content_width;
                        section_title(ui, "General", c, true);

                        #[cfg(not(target_os = "android"))]
                        {
                        let startup_on = self.bridge.launch_on_startup();
                        draw_setting_row(
                            ui,
                            settings_w,
                            "Startup",
                            Some("Open Clotch when Windows starts"),
                            c,
                            |ui| {
                                let mut enabled = startup_on;
                                if draw_toggle_switch(ui, &mut enabled, c) {
                                    let _ = self.bridge.set_launch_on_startup(enabled);
                                    self.show_toast(
                                        if enabled {
                                            "Clotch will start with Windows"
                                        } else {
                                            "Startup launch turned off"
                                        },
                                        None,
                                    );
                                }
                                let badge_txt = if startup_on { "On" } else { "Off" };
                                let badge_col = if startup_on { c.success } else { c.text_3 };
                                ui.label(
                                    RichText::new(badge_txt)
                                        .size(11.5)
                                        .strong()
                                        .color(badge_col),
                                );
                            },
                        );

                        let cur_ver = env!("CARGO_PKG_VERSION");
                        let upd_hint = if let Some(ref upd) = self.store_update {
                            match upd.latest_version {
                                Some(ref v) if !v.is_empty() => {
                                    format!("v{cur_ver} · v{v} ready on Microsoft Store")
                                }
                                _ => format!("v{cur_ver} · update ready on Microsoft Store"),
                            }
                        } else {
                            format!("v{cur_ver} · Microsoft Store")
                        };
                        draw_setting_row(
                            ui,
                            settings_w,
                            "Updates",
                            Some(&upd_hint),
                            c,
                            |ui| {
                                if let Some(ref upd) = self.store_update {
                                    if draw_primary_button(ui, "Update", true, c).clicked() {
                                        crate::core::config::open_microsoft_store_update(
                                            &upd.store_uri,
                                        );
                                    }
                                } else {
                                    let check_lbl = if self.store_update_checking {
                                        "Checking..."
                                    } else {
                                        "Check for updates"
                                    };
                                    if draw_ghost_button(
                                        ui,
                                        check_lbl,
                                        self.store_update_checking,
                                        c,
                                    )
                                    .clicked()
                                        && !self.store_update_checking
                                    {
                                        self.spawn_store_update_check(ctx, true);
                                    }
                                }
                            },
                        );

                        }
                        #[cfg(target_os = "android")]
                        {
                        // Android has no desktop autostart and no Microsoft
                        // Store, so this row is a plain version label instead of
                        // an update control that could never work.
                        draw_setting_row(
                            ui,
                            settings_w,
                            "Version",
                            Some(env!("CARGO_PKG_VERSION")),
                            c,
                            |_ui| {},
                        );

                        }

                        draw_setting_row(ui, settings_w, "Theme", None, c, |ui| {
                            let mut cur_app = match self.appearance {
                                AppearancePreference::System => "System",
                                AppearancePreference::Light => "Light",
                                AppearancePreference::Dark => "Dark",
                            };
                            if draw_segmented_buttons(
                                ui,
                                "app_theme_seg",
                                &["System", "Light", "Dark"],
                                &mut cur_app,
                                c,
                            ) {
                                self.appearance = match cur_app {
                                    "Light" => AppearancePreference::Light,
                                    "Dark" => AppearancePreference::Dark,
                                    _ => AppearancePreference::System,
                                };
                                let _ = self
                                    .bridge
                                    .set_appearance_mode(self.appearance.as_config_str());
                                let eff_dark = self.resolve_effective_dark(ctx);
                                self.apply_theme(ctx, eff_dark);
                            }
                        });

                        let mic_hint = self.selected_mic_missing.as_ref().map(|m| {
                            format!("'{m}' isn't plugged in, using default")
                        });
                        draw_setting_row(
                            ui,
                            settings_w,
                            "Microphone",
                            mic_hint.as_deref(),
                            c,
                            |ui| {
                                if draw_ghost_button(ui, "Rescan", false, c).clicked() {
                                    self.spawn_background_settings_refresh(ctx);
                                }
                                let current_mic = cfg
                                    .mic_device
                                    .clone()
                                    .unwrap_or_else(|| "Default".to_string());
                                let mut selected_mic = current_mic.clone();
                                egui::ComboBox::from_id_salt("settings_mic_combo")
                                    .selected_text(
                                        RichText::new(&selected_mic).size(13.0).color(c.text),
                                    )
                                    .width(210.0)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut selected_mic,
                                            "Default".to_string(),
                                            "Default",
                                        );
                                        for dev in &self.microphones {
                                            ui.selectable_value(
                                                &mut selected_mic,
                                                dev.name.clone(),
                                                &dev.name,
                                            );
                                        }
                                    });
                                if selected_mic != current_mic {
                                    let opt = if selected_mic == "Default" {
                                        None
                                    } else {
                                        Some(selected_mic)
                                    };
                                    let _ = self.bridge.set_mic_device(opt);
                                    let latest_cfg = self.bridge.recorder_config();
                                    self.selected_mic_missing =
                                        check_missing_mic(&latest_cfg, &self.microphones);
                                }
                            },
                        );

                        draw_setting_row(ui, settings_w, "What to record", None, c, |ui| {
                            let current_label = match cfg.audio {
                                AudioMode::Both => "Game + mic",
                                AudioMode::SystemOnly => "Game only",
                                AudioMode::MicOnly => "Mic only",
                                AudioMode::None => "No audio",
                            };
                            let mut selected_label = current_label.to_string();
                            egui::ComboBox::from_id_salt("settings_audio_mode_combo")
                                .selected_text(
                                    RichText::new(&selected_label).size(13.0).color(c.text),
                                )
                                .width(170.0)
                                .show_ui(ui, |ui| {
                                    for opt in
                                        ["Game + mic", "Game only", "Mic only", "No audio"]
                                    {
                                        ui.selectable_value(
                                            &mut selected_label,
                                            opt.to_string(),
                                            opt,
                                        );
                                    }
                                });
                            if selected_label != current_label {
                                let new_mode = match selected_label.as_str() {
                                    "Game only" => AudioMode::SystemOnly,
                                    "Mic only" => AudioMode::MicOnly,
                                    "No audio" => AudioMode::None,
                                    _ => AudioMode::Both,
                                };
                                let _ = self.bridge.update_and_save_config(|c| {
                                    c.audio = new_mode;
                                });
                            }
                        });

                        let is_custom_storage =
                            matches!(cfg.storage.mode, StorageMode::Custom(_));
                        draw_setting_row(
                            ui,
                            settings_w,
                            "Where clips go",
                            // "drive" is Windows language; phones have storage.
                            Some(if cfg!(target_os = "android") {
                                "keeps clips in the app's storage"
                            } else {
                                "picks the drive with the most space"
                            }),
                            c,
                            |ui| {
                                let mut mode_str = if is_custom_storage {
                                    "Custom"
                                } else {
                                    "Automatic"
                                };
                                if draw_segmented_buttons(
                                    ui,
                                    "storage_mode_seg",
                                    &["Automatic", "Custom"],
                                    &mut mode_str,
                                    c,
                                ) {
                                    if mode_str == "Automatic" {
                                        let _ = self.bridge.update_and_save_config(|c| {
                                            c.storage.mode = StorageMode::AutoPartition;
                                        });
                                        self.spawn_background_settings_refresh(ctx);
                                        self.spawn_background_library_scan(ctx);
                                    } else {
                                        let p = PathBuf::from(self.custom_path_buffer.trim());
                                        self.apply_custom_save_folder(p, ctx);
                                    }
                                }
                            },
                        );

                        // Android cannot write a path the user types: the visible
                        // Movies folder belongs to MediaStore. Show the folder
                        // that finished clips are published into instead, and
                        // keep the free-space hint meaningful.
                        #[cfg(target_os = "android")]
                        {
                            let mut publish = cfg.storage.publish_folder.clone();
                            draw_setting_row(
                                ui,
                                settings_w,
                                "Save to",
                                Some("Clips are copied here after recording"),
                                c,
                                |ui| {
                                    // The collection itself is fixed by the
                                    // platform, so only the folder inside it is
                                    // editable.
                                    ui.label(
                                        RichText::new("Movies/")
                                            .font(FontId::monospace(12.0))
                                            .color(c.text_3),
                                    );
                                    ui.add_sized(
                                        [120.0, 26.0],
                                        egui::TextEdit::singleline(&mut publish)
                                            .hint_text("Clotch")
                                            .font(FontId::monospace(12.0)),
                                    );
                                    if publish != cfg.storage.publish_folder {
                                        if draw_ghost_button(ui, "Set", false, c).clicked() {
                                            let cleaned = publish
                                                .trim()
                                                .trim_matches('/')
                                                .to_string();
                                            let applied = self.bridge.update_and_save_config(|c| {
                                                c.storage.publish_folder = cleaned.clone();
                                            });
                                            match applied {
                                                Ok(_) => self.show_toast(
                                                    if cleaned.is_empty() {
                                                        "Clips stay in the app; nothing is copied"
                                                            .to_string()
                                                    } else {
                                                        format!("Clips now save to Movies/{cleaned}")
                                                    },
                                                    None,
                                                ),
                                                Err(err) => self.show_toast(
                                                    format!("Could not save that folder: {err}"),
                                                    None,
                                                ),
                                            }
                                        }
                                    }
                                    let hint = if cfg.storage.publish_folder.is_empty() {
                                        "Off"
                                    } else {
                                        "On"
                                    };
                                    ui.label(
                                        RichText::new(hint)
                                            .size(11.5)
                                            .strong()
                                            .color(if cfg.storage.publish_folder.is_empty() {
                                                c.text_3
                                            } else {
                                                c.success
                                            }),
                                    );
                                },
                            );
                        }

                        let path_sub_hint = match &self.folder_validation_status {
                            Some(Ok(free_gb)) => {
                                if is_custom_storage {
                                    format!("Custom folder · {}", format_free_space(*free_gb))
                                } else {
                                    format!("Picked for you · {}", format_free_space(*free_gb))
                                }
                            }
                            Some(Err(err)) => format!("Can't save here ({err}). Pick another folder."),
                            None => "Picked for you".to_string(),
                        };

                        draw_setting_row(
                            ui,
                            settings_w,
                            "",
                            Some(&path_sub_hint),
                            c,
                            |ui| {
                                if is_custom_storage {
                                    if draw_ghost_button(ui, "Apply", false, c).clicked() {
                                        let p = PathBuf::from(self.custom_path_buffer.trim());
                                        self.apply_custom_save_folder(p, ctx);
                                    }
                                    if draw_ghost_button(ui, "Browse...", false, c).clicked() {
                                        pick_folder_native(
                                            self.async_tx.clone(),
                                            ctx.clone(),
                                        );
                                    }
                                    ui.add_sized(
                                        [200.0, 26.0],
                                        egui::TextEdit::singleline(&mut self.custom_path_buffer)
                                            .font(FontId::monospace(12.0)),
                                    );
                                } else {
                                    // A full Android path is far wider than the
                                    // space left of this row, and a label in a
                                    // right-aligned layout grows leftwards off
                                    // the screen. Show the tail of it and let
                                    // the label truncate if even that is too
                                    // wide.
                                    let shown = short_path_for_display(
                                        self.active_clips_dir_label.as_str(),
                                        settings_w,
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(shown)
                                                .font(FontId::monospace(11.5))
                                                .color(c.text_2),
                                        )
                                        .truncate(),
                                    );
                                }
                            },
                        );

                        // Hotkeys are global OS-level shortcuts, which only the
                        // desktop build can register. Android hides the section
                        // entirely instead of showing keys that do nothing.
                        #[cfg(not(target_os = "android"))]
                        {
                        section_title(ui, "Hotkeys", c, false);

                        draw_setting_row(ui, settings_w, "Hotkeys", None, c, |ui| {
                            let mut kb_mode = if self.keybinds_custom_mode {
                                "Custom"
                            } else {
                                "Default"
                            };
                            if draw_segmented_buttons(
                                ui,
                                "kb_mode_seg",
                                &["Default", "Custom"],
                                &mut kb_mode,
                                c,
                            ) {
                                if kb_mode == "Default" {
                                    self.keybinds_custom_mode = false;
                                    if self.recording_keybind_slot.is_some() {
                                        self.recording_keybind_slot = None;
                                        self.bridge.set_hotkeys_paused(false);
                                    }
                                    self.keybind_error_msg = None;
                                    let _ = self.bridge.set_keybinds(KeybindsConfig::default());
                                } else {
                                    self.keybinds_custom_mode = true;
                                }
                            }
                        });

                        let kb_rows: [(&'static str, &str, &str); 4] = [
                            ("replay_clip", "Save replay", &cfg.keybinds.replay_clip.label),
                            (
                                "direct_clip",
                                "Clip last few seconds",
                                &cfg.keybinds.direct_clip.label,
                            ),
                            (
                                "discord_clip",
                                "Quick clip for Discord",
                                &cfg.keybinds.discord_clip.label,
                            ),
                            (
                                "mic_mute",
                                "Mute mic",
                                &cfg.keybinds.mic_mute.label,
                            ),
                        ];

                        for (slot_id, row_title, key_label) in kb_rows {
                            let is_rec = self.recording_keybind_slot == Some(slot_id);
                            draw_setting_row(ui, settings_w, row_title, None, c, |ui| {
                                let live_rec_label;
                                let display = if is_rec {
                                    if self.recording_held_mods != 0 || !self.recording_held_vks.is_empty() {
                                        live_rec_label = format!(
                                            "{}+...",
                                            format_recording_combo(
                                                self.recording_held_mods,
                                                &self.recording_held_vks
                                            )
                                        );
                                        live_rec_label.as_str()
                                    } else {
                                        "Press keys... (Esc to cancel)"
                                    }
                                } else {
                                    key_label
                                };
                                let btn_resp = draw_keycap_button(
                                    ui,
                                    display,
                                    is_rec,
                                    self.keybinds_custom_mode,
                                    c,
                                );
                                if btn_resp.clicked() && self.keybinds_custom_mode {
                                    self.recording_held_mods = 0;
                                    self.recording_held_vks.clear();
                                    self.recording_wait_release = false;
                                    if is_rec {
                                        self.recording_keybind_slot = None;
                                        self.keybind_error_msg = None;
                                        self.bridge.set_hotkeys_paused(false);
                                    } else {
                                        self.recording_keybind_slot = Some(slot_id);
                                        self.keybind_error_msg = None;
                                        self.bridge.set_hotkeys_paused(true);
                                    }
                                }
                            });
                        }

                        }

                        if let Some(ref kb_err) = self.keybind_error_msg {
                            ui.add_space(4.0);
                            ui.label(RichText::new(kb_err).size(12.0).color(c.danger));
                        }

                        // Cheat-sheet for physical keyboard shortcuts; Android has
                        // no keyboard to press them on.
                        #[cfg(not(target_os = "android"))]
                        {
                        section_title(ui, "App shortcuts", c, false);
                        for entry in crate::gui::APP_SHORTCUT_REGISTRY {
                            draw_setting_row(
                                ui,
                                settings_w,
                                entry.description,
                                None,
                                c,
                                |ui| {
                                    let _ = draw_keycap_button(
                                        ui,
                                        entry.keys_label,
                                        false,
                                        false,
                                        c,
                                    );
                                },
                            );
                        }

                        }

                        section_title(ui, "Recording", c, false);

                        draw_setting_row(ui, settings_w, "Quality", None, c, |ui| {
                            let cur_q = match cfg.quality {
                                Quality::Low => "Low",
                                Quality::Medium => "Medium",
                                Quality::High => "High",
                                Quality::Lossless => "Lossless",
                            };
                            let mut sel_q = cur_q.to_string();
                            egui::ComboBox::from_id_salt("settings_qual_combo")
                                .selected_text(RichText::new(&sel_q).size(13.0).color(c.text))
                                .width(130.0)
                                .show_ui(ui, |ui| {
                                    for opt in ["High", "Medium", "Low", "Lossless"] {
                                        ui.selectable_value(&mut sel_q, opt.to_string(), opt);
                                    }
                                });
                            if sel_q != cur_q {
                                if let Some(parsed) = Quality::parse_str(&sel_q) {
                                    let _ = self.bridge.update_and_save_config(|c| {
                                        c.quality = parsed;
                                    });
                                }
                            }
                        });

                        draw_setting_row(ui, settings_w, "Frame rate", None, c, |ui| {
                            let cur_fps = format!("{} fps", cfg.fps.as_u32());
                            let mut sel_fps = cur_fps.clone();
                            egui::ComboBox::from_id_salt("settings_fps_combo")
                                .selected_text(RichText::new(&sel_fps).size(13.0).color(c.text))
                                .width(130.0)
                                .show_ui(ui, |ui| {
                                    for opt in ["30 fps", "60 fps", "120 fps"] {
                                        ui.selectable_value(&mut sel_fps, opt.to_string(), opt);
                                    }
                                });
                            if sel_fps != cur_fps {
                                let num_str = sel_fps.trim_end_matches(" fps");
                                if let Some(parsed) = Fps::parse_str(num_str) {
                                    let _ = self.bridge.update_and_save_config(|c| {
                                        c.fps = parsed;
                                    });
                                }
                            }
                        });

                        draw_setting_row(ui, settings_w, "Resolution", None, c, |ui| {
                            let cur_res = match (cfg.width, cfg.height) {
                                (2560, 1440) => "1440p",
                                (1280, 720) => "720p",
                                _ => "1080p",
                            };
                            let mut sel_res = cur_res.to_string();
                            egui::ComboBox::from_id_salt("settings_res_combo")
                                .selected_text(RichText::new(&sel_res).size(13.0).color(c.text))
                                .width(130.0)
                                .show_ui(ui, |ui| {
                                    for opt in ["1080p", "1440p", "720p"] {
                                        ui.selectable_value(&mut sel_res, opt.to_string(), opt);
                                    }
                                });
                            if sel_res != cur_res {
                                let _ = self
                                    .bridge
                                    .apply_setting_by_path("capture -> resolution", &sel_res);
                            }
                        });

                        draw_setting_row(ui, settings_w, "Format", None, c, |ui| {
                            let cur_fmt = cfg.container.extension().to_uppercase();
                            let mut sel_fmt = cur_fmt.clone();
                            egui::ComboBox::from_id_salt("settings_fmt_combo")
                                .selected_text(RichText::new(&sel_fmt).size(13.0).color(c.text))
                                .width(110.0)
                                .show_ui(ui, |ui| {
                                    for opt in ["MP4", "MKV"] {
                                        ui.selectable_value(&mut sel_fmt, opt.to_string(), opt);
                                    }
                                });
                            if sel_fmt != cur_fmt {
                                let new_c = if sel_fmt == "MKV" {
                                    Container::Mkv
                                } else {
                                    Container::Mp4
                                };
                                let _ = self.bridge.update_and_save_config(|c| {
                                    c.container = new_c;
                                });
                            }
                        });

                        section_title(ui, "Replay", c, false);

                        draw_setting_row(
                            ui,
                            settings_w,
                            "Auto clip kills",
                            Some("spots kills and highlights on screen"),
                            c,
                            |ui| {
                                let mut hud_on = cfg.auto_clip_visual_detection;
                                if draw_toggle_switch(ui, &mut hud_on, c) {
                                    let _ = self.bridge.set_auto_clip_visual_detection(hud_on);
                                }
                            },
                        );

                        draw_setting_row(
                            ui,
                            settings_w,
                            "Replay time",
                            Some("how far back to save"),
                            c,
                            |ui| {
                                let cur_b = format!("{} s", cfg.buffer_duration_secs);
                                let mut sel_b = cur_b.clone();
                                egui::ComboBox::from_id_salt("settings_buf_combo")
                                    .selected_text(RichText::new(&sel_b).size(13.0).color(c.text))
                                    .width(110.0)
                                    .show_ui(ui, |ui| {
                                        for opt in ["30 s", "60 s", "90 s", "120 s", "300 s"] {
                                            ui.selectable_value(&mut sel_b, opt.to_string(), opt);
                                        }
                                    });
                                if sel_b != cur_b {
                                    if let Ok(v) = sel_b.trim_end_matches(" s").parse::<u64>() {
                                        let _ = self.bridge.update_and_save_config(|c| {
                                            c.buffer_duration_secs = v;
                                        });
                                    }
                                }
                            },
                        );

                        draw_setting_row(
                            ui,
                            settings_w,
                            "Time before play",
                            Some("Seconds saved before the highlight"),
                            c,
                            |ui| {
                            let cur_pre = format!("{} s", cfg.pre_roll_secs);
                            let mut sel_pre = cur_pre.clone();
                            egui::ComboBox::from_id_salt("settings_pre_combo")
                                .selected_text(RichText::new(&sel_pre).size(13.0).color(c.text))
                                .width(110.0)
                                .show_ui(ui, |ui| {
                                    for opt in ["10 s", "14 s", "20 s", "30 s"] {
                                        ui.selectable_value(&mut sel_pre, opt.to_string(), opt);
                                    }
                                });
                            if sel_pre != cur_pre {
                                if let Ok(v) = sel_pre.trim_end_matches(" s").parse::<u64>() {
                                    let _ = self.bridge.update_and_save_config(|c| {
                                        c.pre_roll_secs = v;
                                    });
                                }
                            }
                        });

                        draw_setting_row(
                            ui,
                            settings_w,
                            "Time after play",
                            Some("Extra seconds saved after the highlight"),
                            c,
                            |ui| {
                            let cur_post = format!("{} s", cfg.post_roll_secs);
                            let mut sel_post = cur_post.clone();
                            egui::ComboBox::from_id_salt("settings_post_combo")
                                .selected_text(RichText::new(&sel_post).size(13.0).color(c.text))
                                .width(110.0)
                                .show_ui(ui, |ui| {
                                    for opt in ["8 s", "10 s", "12 s", "15 s"] {
                                        ui.selectable_value(&mut sel_post, opt.to_string(), opt);
                                    }
                                });
                            if sel_post != cur_post {
                                if let Ok(v) = sel_post.trim_end_matches(" s").parse::<u64>() {
                                    let _ = self.bridge.update_and_save_config(|c| {
                                        c.post_roll_secs = v;
                                    });
                                }
                            }
                        });

                        section_title(ui, "Sound", c, false);

                        let stem_unavail_reason = crate::core::config::stem_unavailable_reason(
                            crate::core::config::evaluate_stem_capability_status(
                                &cfg,
                                crate::audio::query_windows_build_number(),
                                crate::audio::last_stem_failure_reason().as_deref(),
                            ),
                        );
                        let sep_hint = stem_unavail_reason
                            .as_deref()
                            .unwrap_or("keeps game, Discord, music, and mic separate");

                        draw_setting_row(
                            ui,
                            settings_w,
                            "Separate audio tracks",
                            Some(sep_hint),
                            c,
                            |ui| {
                                let mut sep = cfg.separate_audio_tracks;
                                if draw_toggle_switch(ui, &mut sep, c) {
                                    let _ = self.bridge.update_and_save_config(|c| {
                                        c.separate_audio_tracks = sep;
                                    });
                                }
                            },
                        );
                        if let Some(ref reason_str) = stem_unavail_reason {
                            if cfg.separate_audio_tracks {
                                ui.add_space(4.0);
                                ui.label(RichText::new(reason_str).size(12.0).color(c.warning));
                            }
                        }

                        draw_setting_row(ui, settings_w, "Audio quality", None, c, |ui| {
                            let cur_br = format!("{} kbps", cfg.audio_bitrate_kbps);
                            let mut sel_br = cur_br.clone();
                            egui::ComboBox::from_id_salt("settings_abr_combo")
                                .selected_text(RichText::new(&sel_br).size(13.0).color(c.text))
                                .width(120.0)
                                .show_ui(ui, |ui| {
                                    for opt in ["96 kbps", "128 kbps", "160 kbps", "192 kbps"] {
                                        ui.selectable_value(&mut sel_br, opt.to_string(), opt);
                                    }
                                });
                            if sel_br != cur_br {
                                if let Ok(v) = sel_br.trim_end_matches(" kbps").parse::<u32>() {
                                    let _ = self.bridge.update_and_save_config(|c| {
                                        c.audio_bitrate_kbps = v;
                                    });
                                }
                            }
                        });

                        section_title(ui, "Storage & performance", c, false);

                        draw_setting_row(
                            ui,
                            settings_w,
                            "Stop recording when space is low",
                            Some("Prevents running out of disk space while recording"),
                            c,
                            |ui| {
                            let cur_gb = format!("{} GB free", cfg.storage.min_free_gb);
                            let mut sel_gb = cur_gb.clone();
                            egui::ComboBox::from_id_salt("settings_free_gb_combo")
                                .selected_text(RichText::new(&sel_gb).size(13.0).color(c.text))
                                .width(130.0)
                                .show_ui(ui, |ui| {
                                    for opt in ["5 GB free", "10 GB free", "20 GB free"] {
                                        ui.selectable_value(&mut sel_gb, opt.to_string(), opt);
                                    }
                                });
                            if sel_gb != cur_gb {
                                if let Ok(v) = sel_gb.trim_end_matches(" GB free").parse::<u64>() {
                                    let _ = self.bridge.update_and_save_config(|c| {
                                        c.storage.min_free_gb = v;
                                    });
                                }
                            }
                        });

                        let cache_hint = if let Some(ref breakdown) = self.cached_storage_breakdown {
                            let videos_mb = (breakdown.videos_bytes as f64) / (1024.0 * 1024.0);
                            let index_kb = (breakdown.library_index_bytes as f64) / 1024.0;
                            let cache_mb = (breakdown.total_cache_bytes() as f64) / (1024.0 * 1024.0);
                            format!(
                                "{videos_mb:.1} MB clips · {index_kb:.1} KB index · {cache_mb:.2} MB cache"
                            )
                        } else {
                            "Calculating storage usage...".to_string()
                        };
                        draw_setting_row(
                            ui,
                            settings_w,
                            "Storage",
                            Some(&cache_hint),
                            c,
                            |ui| {
                                if draw_ghost_button(ui, "Clear cache", false, c).clicked() {
                                    let _ = self.bridge.purge_cache_and_tmp_storage();
                                    self.thumb_cache.clear();
                                    self.thumb_inflight.clear();
                                    self.cached_thumb_disk_bytes = 0;
                                    self.cached_storage_breakdown = None;
                                    self.spawn_background_settings_refresh(ctx);
                                    self.show_toast("Cache cleared", None);
                                }
                            },
                        );

                        draw_setting_row(
                            ui,
                            settings_w,
                            "Diagnostic logs",
                            Some("Saves performance info to help fix bugs"),
                            c,
                            |ui| {
                                let mut diag_on = cfg.diagnostics_enabled
                                    || crate::recorder::diag::is_diagnostics_enabled();
                                if draw_toggle_switch(ui, &mut diag_on, c) {
                                    crate::recorder::diag::set_diagnostics_enabled(diag_on);
                                    let _ = self.bridge.update_and_save_config(|c| {
                                        c.diagnostics_enabled = diag_on;
                                    });
                                }
                            },
                        );

                        let mut cleanup_clicked = false;
                        let mut open_app_data = false;
                        draw_setting_row(
                            ui,
                            settings_w,
                            "App data",
                            Some(self.app_data_hint.as_str()),
                            c,
                            |ui| {
                                if draw_ghost_button(ui, "Clean up", false, c).clicked() {
                                    cleanup_clicked = true;
                                }
                                if draw_ghost_button(ui, "Open folder", false, c).clicked() {
                                    open_app_data = true;
                                }
                            },
                        );
                        if cleanup_clicked {
                            let freed = crate::core::config::enforce_unified_cache_budget();
                            let freed_kb = (freed as f64) / 1024.0;
                            self.cached_storage_breakdown = None;
                            self.spawn_background_settings_refresh(ctx);
                            self.show_toast(format!("Done, freed {freed_kb:.1} KB"), None);
                        }
                        if open_app_data {
                            crate::gui::reveal_file_in_explorer(&self.app_data_root);
                        }

                        section_title(ui, "Discord", c, false);

                        draw_setting_row(
                            ui,
                            settings_w,
                            "Show status on Discord",
                            Some("Shows what you're playing on Discord"),
                            c,
                            |ui| {
                                let rpc_currently_on = self.bridge.discord_rpc_enabled();
                                let mut rpc = rpc_currently_on;
                                if draw_toggle_switch(ui, &mut rpc, c) {
                                    let _ = self.bridge.set_discord_rpc_enabled(rpc);
                                    self.show_toast(
                                        if rpc {
                                            "Discord status on"
                                        } else {
                                            "Discord status off"
                                        },
                                        None,
                                    );
                                }
                                let badge_txt = if rpc_currently_on { "On" } else { "Off" };
                                let badge_col = if rpc_currently_on { c.success } else { c.text_3 };
                                ui.label(
                                    RichText::new(badge_txt)
                                        .size(11.5)
                                        .strong()
                                        .color(badge_col),
                                );
                            },
                        );

                        section_title(ui, "Privacy", c, false);

                        draw_setting_row(
                            ui,
                            settings_w,
                            "Share anonymous stats",
                            Some("Sends anonymous PC and gameplay stats to help improve Clotch."),
                            c,
                            |ui| {
                                let mut stats = self.bridge.share_anonymous_stats();
                                if draw_toggle_switch(ui, &mut stats, c) {
                                    let _ = self.bridge.set_privacy_share_anonymous_stats(stats);
                                }
                                if stats && draw_ghost_button(ui, "Sync now", false, c).clicked() {
                                    self.bridge.trigger_firebase_telemetry_sync_now();
                                    self.show_toast("Syncing stats...", None);
                                }
                            },
                        );

                        ui.add_space(40.0);
                });
            });
    }
}

pub(crate) fn check_missing_mic(
    cfg: &crate::recorder::config::RecorderConfig,
    mics: &[AudioInputDeviceInfo],
) -> Option<String> {
    let saved = cfg.mic_device.as_deref()?.trim();
    if saved.is_empty()
        || saved.eq_ignore_ascii_case("default")
        || saved.eq_ignore_ascii_case("auto")
    {
        return None;
    }
    let exists = mics
        .iter()
        .any(|d| d.name.eq_ignore_ascii_case(saved) || d.id.eq_ignore_ascii_case(saved));
    if exists {
        None
    } else {
        Some(saved.to_string())
    }
}

/// Shortens a save path so it fits in a settings row.
///
/// `/data/user/0/app.clotch/files/ClotchClips` is about 40 characters and the
/// value column is a fraction of that on a phone, so only the last two
/// segments are shown there. Wide windows keep the whole path.
fn short_path_for_display(path: &str, row_width: f32) -> String {
    if row_width >= 520.0 {
        return path.to_string();
    }
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 2 {
        return path.to_string();
    }
    format!(".../{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
}

/// Free space, rounded the way a person would say it.
///
/// Values under 10 GB keep one decimal because the difference between 2 and 3
/// GB matters when space is tight; above that a whole number is plenty and
/// avoids the "50.0 GB" look of a placeholder.
fn format_free_space(gb: f64) -> String {
    if gb < 10.0 {
        format!("{gb:.1} GB free")
    } else {
        format!("{:.0} GB free", gb)
    }
}

pub(crate) fn format_hotkey(mods: Modifiers, key_token: &str) -> String {
    let mut parts = Vec::new();
    if mods.ctrl {
        parts.push("Ctrl");
    }
    if mods.alt {
        parts.push("Alt");
    }
    if mods.shift {
        parts.push("Shift");
    }
    parts.push(key_token);
    parts.join("+")
}

pub(crate) fn vk_to_token(vk: u32) -> Option<String> {
    match vk {
        0x70..=0x87 => Some(format!("F{}", vk - 0x70 + 1)),
        0x41..=0x5A => Some(((vk as u8) as char).to_string()),
        0x30..=0x39 => Some(((vk as u8) as char).to_string()),
        0x60..=0x69 => Some(format!("Numpad{}", vk - 0x60)),
        0x2D => Some("Insert".to_string()),
        0x2E => Some("Delete".to_string()),
        0x24 => Some("Home".to_string()),
        0x23 => Some("End".to_string()),
        0x21 => Some("PageUp".to_string()),
        0x22 => Some("PageDown".to_string()),
        0x2C => Some("PrintScreen".to_string()),
        0x91 => Some("ScrollLock".to_string()),
        0x13 => Some("Pause".to_string()),
        0x20 => Some("Space".to_string()),
        0x09 => Some("Tab".to_string()),
        0x0D => Some("Enter".to_string()),
        0x08 => Some("Backspace".to_string()),
        0x26 => Some("Up".to_string()),
        0x28 => Some("Down".to_string()),
        0x25 => Some("Left".to_string()),
        0x27 => Some("Right".to_string()),
        0x6A => Some("NumpadMultiply".to_string()),
        0x6B => Some("NumpadAdd".to_string()),
        0x6D => Some("NumpadSubtract".to_string()),
        0x6E => Some("NumpadDecimal".to_string()),
        0x6F => Some("NumpadDivide".to_string()),
        0xC0 => Some("`".to_string()),
        0xBD => Some("-".to_string()),
        0xBB => Some("=".to_string()),
        0xDB => Some("[".to_string()),
        0xDD => Some("]".to_string()),
        0xDC => Some("\\".to_string()),
        0xBA => Some(";".to_string()),
        0xDE => Some("'".to_string()),
        0xBC => Some(",".to_string()),
        0xBE => Some(".".to_string()),
        0xBF => Some("/".to_string()),
        _ => None,
    }
}

pub(crate) fn format_recording_combo(mods: u32, vks: &[u32]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if (mods & crate::recorder::engine::config::MOD_CONTROL_FLAG) != 0 {
        parts.push("Ctrl".to_string());
    }
    if (mods & crate::recorder::engine::config::MOD_ALT_FLAG) != 0 {
        parts.push("Alt".to_string());
    }
    if (mods & crate::recorder::engine::config::MOD_SHIFT_FLAG) != 0 {
        parts.push("Shift".to_string());
    }
    if (mods & crate::recorder::engine::config::MOD_WIN_FLAG) != 0 {
        parts.push("Win".to_string());
    }
    for &vk in vks {
        if let Some(tok) = vk_to_token(vk) {
            parts.push(tok);
        }
    }
    parts.join("+")
}

pub(crate) fn key_to_token(key: Key) -> Option<String> {
    let tok = match key {
        Key::F1 => "F1",
        Key::F2 => "F2",
        Key::F3 => "F3",
        Key::F4 => "F4",
        Key::F5 => "F5",
        Key::F6 => "F6",
        Key::F7 => "F7",
        Key::F8 => "F8",
        Key::F9 => "F9",
        Key::F10 => "F10",
        Key::F11 => "F11",
        Key::F12 => "F12",
        Key::F13 => "F13",
        Key::F14 => "F14",
        Key::F15 => "F15",
        Key::F16 => "F16",
        Key::F17 => "F17",
        Key::F18 => "F18",
        Key::F19 => "F19",
        Key::F20 => "F20",
        Key::F21 => "F21",
        Key::F22 => "F22",
        Key::F23 => "F23",
        Key::F24 => "F24",
        Key::A => "A",
        Key::B => "B",
        Key::C => "C",
        Key::D => "D",
        Key::E => "E",
        Key::F => "F",
        Key::G => "G",
        Key::H => "H",
        Key::I => "I",
        Key::J => "J",
        Key::K => "K",
        Key::L => "L",
        Key::M => "M",
        Key::N => "N",
        Key::O => "O",
        Key::P => "P",
        Key::Q => "Q",
        Key::R => "R",
        Key::S => "S",
        Key::T => "T",
        Key::U => "U",
        Key::V => "V",
        Key::W => "W",
        Key::X => "X",
        Key::Y => "Y",
        Key::Z => "Z",
        Key::Num0 => "0",
        Key::Num1 => "1",
        Key::Num2 => "2",
        Key::Num3 => "3",
        Key::Num4 => "4",
        Key::Num5 => "5",
        Key::Num6 => "6",
        Key::Num7 => "7",
        Key::Num8 => "8",
        Key::Num9 => "9",
        Key::Space => "Space",
        Key::Tab => "Tab",
        Key::Backspace => "Backspace",
        Key::Insert => "Insert",
        Key::Delete => "Delete",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "PageUp",
        Key::PageDown => "PageDown",
        Key::ArrowUp => "Up",
        Key::ArrowDown => "Down",
        Key::ArrowLeft => "Left",
        Key::ArrowRight => "Right",
        _ => return None,
    };
    Some(tok.to_string())
}

pub(crate) fn pick_folder_native(tx: Sender<UiAsyncMessage>, ctx: egui::Context) {
    let _ = std::thread::Builder::new()
        .name("clotch-folder-picker-sta".to_string())
        .spawn(move || {
            #[cfg(windows)]
            {
                use std::ffi::c_void;
                use windows::core::GUID;
                use windows::Win32::System::Com::{
                    CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
                    COINIT_APARTMENTTHREADED,
                };

                #[repr(C)]
                struct RawShellItemVtbl {
                    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
                    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
                    release: unsafe extern "system" fn(*mut c_void) -> u32,
                    bind_to_handler: *const c_void,
                    get_parent: *const c_void,
                    get_display_name: unsafe extern "system" fn(*mut c_void, u32, *mut *mut u16) -> i32,
                }

                #[repr(C)]
                struct RawShellItem {
                    vtbl: *const RawShellItemVtbl,
                }

                #[repr(C)]
                struct RawFileOpenDialogVtbl {
                    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
                    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
                    release: unsafe extern "system" fn(*mut c_void) -> u32,
                    show: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
                    set_file_types: *const c_void,
                    set_file_type_index: *const c_void,
                    get_file_type_index: *const c_void,
                    advise: *const c_void,
                    unadvise: *const c_void,
                    set_options: unsafe extern "system" fn(*mut c_void, u32) -> i32,
                    get_options: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
                    set_default_folder: *const c_void,
                    set_folder: *const c_void,
                    get_folder: *const c_void,
                    get_current_selection: *const c_void,
                    set_file_name: *const c_void,
                    get_file_name: *const c_void,
                    set_title: *const c_void,
                    set_ok_button_label: *const c_void,
                    set_file_name_label: *const c_void,
                    get_result: unsafe extern "system" fn(*mut c_void, *mut *mut RawShellItem) -> i32,
                }

                #[repr(C)]
                struct RawFileOpenDialog {
                    vtbl: *const RawFileOpenDialogVtbl,
                }

                #[link(name = "ole32")]
                extern "system" {
                    fn CoCreateInstance(
                        rclsid: *const GUID,
                        punkouter: *mut c_void,
                        dwclscontext: u32,
                        riid: *const GUID,
                        ppv: *mut *mut c_void,
                    ) -> i32;
                }

                const CLSID_FILE_OPEN_DIALOG: GUID =
                    GUID::from_u128(0xdc1c5a9c_e88a_4dde_a5a1_60f82a20aef7);
                const IID_IFILE_OPEN_DIALOG: GUID =
                    GUID::from_u128(0xd57c7288_d4ad_4768_be02_9d969532d960);
                const FOS_NOCHANGEDIR: u32 = 0x0000_0008;
                const FOS_PICKFOLDERS: u32 = 0x0000_0020;
                const FOS_FORCEFILESYSTEM: u32 = 0x0000_0040;
                const SIGDN_FILESYSPATH: u32 = 0x8005_8000;

                unsafe {
                    let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                    let should_uninit = hr.is_ok();
                    let mut dialog_ptr: *mut c_void = std::ptr::null_mut();
                    let create_hr = CoCreateInstance(
                        &CLSID_FILE_OPEN_DIALOG,
                        std::ptr::null_mut(),
                        CLSCTX_INPROC_SERVER.0,
                        &IID_IFILE_OPEN_DIALOG,
                        &mut dialog_ptr,
                    );
                    if create_hr >= 0 && !dialog_ptr.is_null() {
                        let dialog = dialog_ptr as *mut RawFileOpenDialog;
                        let vtbl = &*(*dialog).vtbl;
                        let mut opts: u32 = 0;
                        if (vtbl.get_options)(dialog_ptr, &mut opts) >= 0 {
                            let _ = (vtbl.set_options)(
                                dialog_ptr,
                                opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR,
                            );
                        }
                        if (vtbl.show)(dialog_ptr, std::ptr::null_mut()) >= 0 {
                            let mut item_ptr: *mut RawShellItem = std::ptr::null_mut();
                            if (vtbl.get_result)(dialog_ptr, &mut item_ptr) >= 0
                                && !item_ptr.is_null()
                            {
                                let item_vtbl = &*(*item_ptr).vtbl;
                                let mut psz_name: *mut u16 = std::ptr::null_mut();
                                if (item_vtbl.get_display_name)(
                                    item_ptr as *mut c_void,
                                    SIGDN_FILESYSPATH,
                                    &mut psz_name,
                                ) >= 0
                                    && !psz_name.is_null()
                                {
                                    let mut len = 0usize;
                                    while *psz_name.add(len) != 0 {
                                        len += 1;
                                    }
                                    let slice = std::slice::from_raw_parts(psz_name, len);
                                    let chosen = String::from_utf16_lossy(slice);
                                    CoTaskMemFree(Some(psz_name as *const c_void));
                                    let trimmed = chosen.trim();
                                    if !trimmed.is_empty() {
                                        let _ = tx.send(UiAsyncMessage::CustomSaveFolderPicked(
                                            PathBuf::from(trimmed),
                                        ));
                                        crate::gui::request_single_repaint(&ctx);
                                    }
                                }
                                let _ = (item_vtbl.release)(item_ptr as *mut c_void);
                            }
                        }
                        let _ = (vtbl.release)(dialog_ptr);
                    }
                    if should_uninit {
                        CoUninitialize();
                    }
                }
            }
            #[cfg(not(windows))]
            {
                let _ = (tx, ctx);
            }
        });
}