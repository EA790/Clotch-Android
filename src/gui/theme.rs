#![allow(dead_code, unused_imports)]
use std::path::Path;
use eframe::egui::{
    self, Align, Color32, CursorIcon, FontData, FontDefinitions, FontFamily, FontId, Key, Layout,
    Modifiers, Pos2, Rect, RichText, Margin, CornerRadius, Sense, Stroke, UiBuilder, Vec2,
};

#[derive(Clone, Copy, Debug)]
pub struct ThemeColors {
    pub bg: Color32,
    pub surface: Color32,
    pub surface_2: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub text: Color32,
    pub text_2: Color32,
    pub text_3: Color32,
    pub accent: Color32,
    pub accent_text: Color32,
    pub accent_soft: Color32,
    pub success: Color32,
    pub danger: Color32,
    pub stage_bg: Color32,
    pub stage_overlay: Color32,
    pub stage_handle: Color32,
    pub warning: Color32,
    pub danger_soft: Color32,
    pub timeline_waveform: Color32,
    pub timeline_hatch: Color32,
}

impl ThemeColors {
    pub fn light() -> Self {
        Self {
            bg: Color32::from_rgb(246, 245, 242),
            surface: Color32::from_rgb(255, 255, 255),
            surface_2: Color32::from_rgb(239, 237, 232),
            border: Color32::from_rgb(226, 223, 216),
            border_strong: Color32::from_rgb(201, 196, 186),
            text: Color32::from_rgb(22, 22, 21),
            text_2: Color32::from_rgb(107, 105, 99),
            text_3: Color32::from_rgb(154, 151, 143),
            accent: Color32::from_rgb(43, 92, 230),
            accent_text: Color32::from_rgb(255, 255, 255),
            accent_soft: Color32::from_rgba_unmultiplied(43, 92, 230, 22),
            success: Color32::from_rgb(22, 163, 74),
            danger: Color32::from_rgb(194, 59, 42),
            stage_bg: Color32::from_rgb(5, 5, 6),
            stage_overlay: Color32::from_black_alpha(155),
            stage_handle: Color32::WHITE,
            warning: Color32::from_rgb(245, 158, 11),
            danger_soft: Color32::from_rgba_unmultiplied(194, 59, 42, 32),
            timeline_waveform: Color32::from_rgba_unmultiplied(43, 92, 230, 150),
            timeline_hatch: Color32::from_rgba_unmultiplied(194, 59, 42, 95),
        }
    }

    pub fn dark() -> Self {
        Self {
            bg: Color32::from_rgb(11, 11, 12),
            surface: Color32::from_rgb(17, 17, 19),
            surface_2: Color32::from_rgb(28, 28, 31),
            border: Color32::from_rgb(31, 31, 35),
            border_strong: Color32::from_rgb(48, 48, 54),
            text: Color32::from_rgb(244, 244, 246),
            text_2: Color32::from_rgb(156, 160, 171),
            text_3: Color32::from_rgb(104, 108, 118),
            accent: Color32::from_rgb(37, 99, 235),
            accent_text: Color32::from_rgb(255, 255, 255),
            accent_soft: Color32::from_rgb(19, 56, 108),
            success: Color32::from_rgb(34, 197, 94),
            danger: Color32::from_rgb(228, 84, 72),
            stage_bg: Color32::from_rgb(22, 22, 25),
            stage_overlay: Color32::from_black_alpha(165),
            stage_handle: Color32::WHITE,
            warning: Color32::from_rgb(245, 158, 11),
            danger_soft: Color32::from_rgba_unmultiplied(228, 84, 72, 36),
            timeline_waveform: Color32::from_rgba_unmultiplied(59, 130, 246, 165),
            timeline_hatch: Color32::from_rgba_unmultiplied(228, 84, 72, 110),
        }
    }
}

pub fn draw_sidebar_vector_icon(painter: &egui::Painter, center: Pos2, kind: &str, col: Color32) {
    let st = Stroke::new(1.4_f32, col);
    match kind {
        "grid" => {
            for dy in [-3.5f32, 2.0f32] {
                for dx in [-3.5f32, 2.0f32] {
                    let r = Rect::from_min_size(
                        Pos2::new(center.x + dx - 1.0, center.y + dy - 1.0),
                        Vec2::new(4.2, 4.2),
                    );
                    painter.rect_filled(r, CornerRadius::same(1), col);
                }
            }
        }
        "play" => {
            let p1 = Pos2::new(center.x - 3.5, center.y - 4.8);
            let p2 = Pos2::new(center.x - 3.5, center.y + 4.8);
            let p3 = Pos2::new(center.x + 4.8, center.y);
            painter.line_segment([p1, p2], st);
            painter.line_segment([p2, p3], st);
            painter.line_segment([p3, p1], st);
        }
        "clock" => {
            painter.circle_stroke(center, 5.5, st);
            painter.line_segment(
                [center, Pos2::new(center.x, center.y - 3.2)],
                st,
            );
            painter.line_segment(
                [center, Pos2::new(center.x + 2.5, center.y + 1.2)],
                st,
            );
        }
        "star" => {
            let r_top = Pos2::new(center.x, center.y - 5.2);
            let r_br = Pos2::new(center.x + 4.2, center.y + 4.5);
            let r_bl = Pos2::new(center.x - 4.2, center.y + 4.5);
            let r_l = Pos2::new(center.x - 5.0, center.y - 1.5);
            let r_r = Pos2::new(center.x + 5.0, center.y - 1.5);
            painter.line_segment([r_top, r_br], st);
            painter.line_segment([r_br, r_l], st);
            painter.line_segment([r_l, r_r], st);
            painter.line_segment([r_r, r_bl], st);
            painter.line_segment([r_bl, r_top], st);
        }
        "stats" => {
            painter.line_segment(
                [Pos2::new(center.x - 4.0, center.y + 4.5), Pos2::new(center.x - 4.0, center.y + 0.5)],
                Stroke::new(1.8_f32, col),
            );
            painter.line_segment(
                [Pos2::new(center.x, center.y + 4.5), Pos2::new(center.x, center.y - 4.5)],
                Stroke::new(1.8_f32, col),
            );
            painter.line_segment(
                [Pos2::new(center.x + 4.0, center.y + 4.5), Pos2::new(center.x + 4.0, center.y - 2.0)],
                Stroke::new(1.8_f32, col),
            );
        }
        "settings" => {
            painter.circle_stroke(center, 3.2, st);
            for &(dx, dy) in &[
                (0.0f32, -5.2f32),
                (0.0, 5.2),
                (-5.2, 0.0),
                (5.2, 0.0),
                (-3.6, -3.6),
                (3.6, -3.6),
                (-3.6, 3.6),
                (3.6, 3.6),
            ] {
                painter.circle_filled(Pos2::new(center.x + dx, center.y + dy), 1.0, col);
            }
        }
        "pause" => {
            let l_rect = Rect::from_center_size(Pos2::new(center.x - 2.4, center.y), Vec2::new(2.2, 9.2));
            let r_rect = Rect::from_center_size(Pos2::new(center.x + 2.4, center.y), Vec2::new(2.2, 9.2));
            painter.rect_filled(l_rect, CornerRadius::same(1), col);
            painter.rect_filled(r_rect, CornerRadius::same(1), col);
        }
        "more" => {
            for dx in [-4.2f32, 0.0, 4.2] {
                painter.circle_filled(Pos2::new(center.x + dx, center.y), 1.35, col);
            }
        }
        "fullscreen" => {
            let d = 4.6f32;
            let s = 2.4f32;
            painter.line_segment([Pos2::new(center.x - d, center.y - d), Pos2::new(center.x - d + s, center.y - d)], st);
            painter.line_segment([Pos2::new(center.x - d, center.y - d), Pos2::new(center.x - d, center.y - d + s)], st);
            painter.line_segment([Pos2::new(center.x + d, center.y - d), Pos2::new(center.x + d - s, center.y - d)], st);
            painter.line_segment([Pos2::new(center.x + d, center.y - d), Pos2::new(center.x + d, center.y - d + s)], st);
            painter.line_segment([Pos2::new(center.x - d, center.y + d), Pos2::new(center.x - d + s, center.y + d)], st);
            painter.line_segment([Pos2::new(center.x - d, center.y + d), Pos2::new(center.x - d, center.y + d - s)], st);
            painter.line_segment([Pos2::new(center.x + d, center.y + d), Pos2::new(center.x + d - s, center.y + d)], st);
            painter.line_segment([Pos2::new(center.x + d, center.y + d), Pos2::new(center.x + d, center.y + d - s)], st);
        }
        "undo" => {
            painter.line_segment([Pos2::new(center.x - 4.2, center.y - 1.0), Pos2::new(center.x + 3.8, center.y - 1.0)], st);
            painter.line_segment([Pos2::new(center.x + 3.8, center.y - 1.0), Pos2::new(center.x + 3.8, center.y + 3.5)], st);
            painter.line_segment([Pos2::new(center.x - 4.2, center.y - 1.0), Pos2::new(center.x - 1.2, center.y - 3.8)], st);
            painter.line_segment([Pos2::new(center.x - 4.2, center.y - 1.0), Pos2::new(center.x - 1.2, center.y + 1.8)], st);
        }
        "redo" => {
            painter.line_segment([Pos2::new(center.x + 4.2, center.y - 1.0), Pos2::new(center.x - 3.8, center.y - 1.0)], st);
            painter.line_segment([Pos2::new(center.x - 3.8, center.y - 1.0), Pos2::new(center.x - 3.8, center.y + 3.5)], st);
            painter.line_segment([Pos2::new(center.x + 4.2, center.y - 1.0), Pos2::new(center.x + 1.2, center.y - 3.8)], st);
            painter.line_segment([Pos2::new(center.x + 4.2, center.y - 1.0), Pos2::new(center.x + 1.2, center.y + 1.8)], st);
        }
        "keyframe" => {
            let top = Pos2::new(center.x, center.y - 4.5);
            let right = Pos2::new(center.x + 4.5, center.y);
            let bot = Pos2::new(center.x, center.y + 4.5);
            let left = Pos2::new(center.x - 4.5, center.y);
            painter.line_segment([top, right], st);
            painter.line_segment([right, bot], st);
            painter.line_segment([bot, left], st);
            painter.line_segment([left, top], st);
        }
        _ => {}
    }
}

pub fn draw_sidebar_nav_row(
    ui: &mut egui::Ui,
    icon_kind: &str,
    label: &str,
    badge: Option<usize>,
    active: bool,
    dot_color: Option<Color32>,
    c: ThemeColors,
) -> egui::Response {
    let _ = (icon_kind, dot_color);
    let row_w = (ui.available_width() - 12.0).max(140.0);
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(row_w, 30.0), Sense::click());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if active {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(2), c.accent_soft);
        } else if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(2), c.surface_2);
        }

        let fg_col = if active || resp.hovered() {
            c.text
        } else {
            c.text_2
        };

        ui.painter().text(
            Pos2::new(rect.min.x + 10.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            FontId::proportional(12.5),
            fg_col,
        );

        if let Some(cnt) = badge {
            let badge_col = if active { c.text_2 } else { c.text_3 };
            ui.painter().text(
                Pos2::new(rect.max.x - 10.0, rect.center().y),
                egui::Align2::RIGHT_CENTER,
                cnt.to_string(),
                FontId::proportional(12.0),
                badge_col,
            );
        }
        resp
    })
    .inner
}

pub fn draw_danger_button(ui: &mut egui::Ui, label: &str, c: ThemeColors) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::proportional(12.5),
        c.danger,
    );
    let size = Vec2::new(galley.size().x + 22.0, 28.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let fill = if resp.hovered() {
        Color32::from_rgba_unmultiplied(228, 84, 72, 36)
    } else {
        c.surface
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(6),
        fill,
        Stroke::new(1.0_f32, c.danger), egui::StrokeKind::Middle,);
    ui.painter().galley(
        Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        c.danger,
    );
    resp
}

pub fn section_title(ui: &mut egui::Ui, text: &str, c: ThemeColors, first: bool) {
    if !first {
        ui.add_space(28.0);
    }
    ui.label(RichText::new(text).size(12.0).color(c.text_3));
    ui.add_space(8.0);
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 1.0), Sense::hover());
    ui.painter()
        .line_segment([rect.left_top(), rect.right_top()], Stroke::new(1.0_f32, c.border));
}

pub fn draw_setting_row<R>(
    ui: &mut egui::Ui,
    width: f32,
    label: &str,
    hint: Option<&str>,
    c: ThemeColors,
    add_right: impl FnOnce(&mut egui::Ui) -> R,
) {
    // Below this width a 52/48 split leaves the label and its control fighting
    // for the same pixels: "Where clips go" and its segmented buttons overlapped
    // on a 378 pt phone. There the label goes on its own line and the control
    // sits under it, using the full width.
    let stacked = width < 430.0;

    if stacked {
        let label_h = if hint.is_some() { 30.0 } else { 24.0 };
        let control_h = 40.0;
        let (rect, _) = ui.allocate_exact_size(
            Vec2::new(width, label_h + control_h + 6.0),
            Sense::hover(),
        );

        let label_rect = Rect::from_min_max(
            rect.min,
            Pos2::new(rect.max.x, rect.min.y + label_h),
        );
        let control_rect = Rect::from_min_max(
            Pos2::new(rect.min.x, rect.min.y + label_h + 6.0),
            Pos2::new(rect.max.x, rect.min.y + label_h + 6.0 + control_h),
        );

        let mut label_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(label_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        if !label.is_empty() {
            label_ui.add(
                egui::Label::new(RichText::new(label).size(14.0).color(c.text)).truncate(),
            );
        }
        if let Some(h) = hint {
            label_ui.add(
                egui::Label::new(RichText::new(h).size(12.0).color(c.text_3)).truncate(),
            );
        }

        let mut control_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(control_rect)
                .layout(Layout::left_to_right(Align::Center)),
        );
        control_ui.spacing_mut().item_spacing.x = 8.0;
        add_right(&mut control_ui);

        ui.painter().line_segment(
            [
                Pos2::new(rect.min.x, rect.max.y),
                Pos2::new(rect.max.x, rect.max.y),
            ],
            Stroke::new(1.0_f32, c.border),
        );
        return;
    }

    let row_h = if hint.is_some() { 54.0 } else { 44.0 };
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::hover());

    let left_w = (width * 0.52).max(120.0);
    let left_rect = Rect::from_min_max(
        rect.min,
        Pos2::new((rect.min.x + left_w).min(rect.max.x), rect.max.y),
    );
    let right_rect = Rect::from_min_max(
        Pos2::new((rect.min.x + left_w).min(rect.max.x), rect.min.y),
        rect.max,
    );

    let mut left_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(left_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    left_ui.vertical(|ui| {
        if hint.is_some() {
            ui.add_space(8.0);
        } else {
            ui.add_space(12.0);
        }
        if !label.is_empty() {
            ui.add(
                egui::Label::new(RichText::new(label).size(13.5).color(c.text)).truncate(),
            );
        }
        if let Some(h) = hint {
            ui.add(egui::Label::new(RichText::new(h).size(12.0).color(c.text_3)).truncate());
        }
    });

    let mut right_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(right_rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    right_ui.spacing_mut().item_spacing.x = 8.0;
    add_right(&mut right_ui);

    ui.painter().line_segment(
        [
            Pos2::new(rect.min.x, rect.max.y),
            Pos2::new(rect.max.x, rect.max.y),
        ],
        Stroke::new(1.0_f32, c.border),
    );
}

pub fn draw_stem_row(
    ui: &mut egui::Ui,
    width: f32,
    label: &str,
    enabled: bool,
    solo: bool,
    muted_visual: bool,
    interactive: bool,
    volume_pct: &mut u32,
    c: ThemeColors,
) -> (bool, bool) {
    let mut toggle_clicked = false;
    let mut solo_clicked = false;

    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 44.0), Sense::hover());
    let left_w = (width - 210.0).max(90.0);
    let left_rect = Rect::from_min_max(
        rect.min,
        Pos2::new((rect.min.x + left_w).min(rect.max.x), rect.max.y),
    );
    let right_rect = Rect::from_min_max(
        Pos2::new((rect.min.x + left_w).min(rect.max.x), rect.min.y),
        rect.max,
    );

    let mut left_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(left_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    let label_col = if muted_visual { c.text_3 } else { c.text };
    left_ui.add(egui::Label::new(RichText::new(label).size(13.5).color(label_col)).truncate());

    let mut right_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(right_rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    right_ui.spacing_mut().item_spacing.x = 8.0;

    right_ui.add_enabled_ui(interactive, |ui| {
        let mut enabled_copy = enabled;
        if draw_toggle_switch(ui, &mut enabled_copy, c) {
            toggle_clicked = true;
        }
        let solo_resp = draw_mini_pill(ui, "Solo", solo, c);
        if solo_resp.clicked() {
            solo_clicked = true;
        }
        ui.label(
            RichText::new(format!("{volume_pct}%"))
                .font(FontId::monospace(11.0))
                .color(c.text_2),
        );
        let mut v_f32 = *volume_pct as f32;
        let slider = egui::Slider::new(&mut v_f32, 0.0..=150.0)
            .show_value(false)
            .trailing_fill(true);
        if ui.add_sized([74.0, 18.0], slider).changed() {
            *volume_pct = v_f32.round() as u32;
        }
    });

    ui.painter().line_segment(
        [
            Pos2::new(rect.min.x, rect.max.y),
            Pos2::new(rect.max.x, rect.max.y),
        ],
        Stroke::new(1.0_f32, c.border),
    );

    (toggle_clicked, solo_clicked)
}

pub fn draw_toggle_switch(ui: &mut egui::Ui, on: &mut bool, c: ThemeColors) -> bool {
    let desired = Vec2::new(34.0, 20.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    if resp.hovered() && ui.is_enabled() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let mut changed = false;
    if resp.clicked() && ui.is_enabled() {
        *on = !*on;
        changed = true;
    }
    let bg = if *on { c.accent } else { c.border_strong };
    ui.painter().rect_filled(rect, CornerRadius::same(10), bg);
    let knob_x = if *on {
        rect.max.x - 10.0
    } else {
        rect.min.x + 10.0
    };
    let knob_col = if *on {
        c.accent_text
    } else {
        Color32::from_rgb(250, 250, 248)
    };
    ui.painter()
        .circle_filled(Pos2::new(knob_x, rect.center().y), 7.0, knob_col);
    changed
}

pub fn draw_segmented_buttons(
    ui: &mut egui::Ui,
    id_salt: &str,
    options: &[&'static str],
    current: &mut &str,
    c: ThemeColors,
) -> bool {
    let mut changed = false;
    egui::Frame::none()
        .fill(c.surface)
        .stroke(Stroke::new(1.0_f32, c.border))
        .rounding(CornerRadius::same(6))
        .inner_margin(Margin::same(2))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            for &opt in options.iter() {
                let active = *current == opt;
                let galley = ui.painter().layout_no_wrap(
                    opt.to_string(),
                    FontId::proportional(12.5),
                    if active { c.accent_text } else { c.text_2 },
                );
                let btn_size = Vec2::new(galley.size().x + 20.0, 24.0);
                let (rect, resp) = ui.allocate_exact_size(btn_size, Sense::click());
                let _ = id_salt;
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                if active {
                    ui.painter()
                        .rect_filled(rect, CornerRadius::same(4), c.accent);
                } else if resp.hovered() {
                    ui.painter()
                        .rect_filled(rect, CornerRadius::same(4), c.surface_2);
                }
                ui.painter().galley(
                    Pos2::new(
                        rect.center().x - galley.size().x * 0.5,
                        rect.center().y - galley.size().y * 0.5,
                    ),
                    galley,
                    if active { c.accent_text } else { c.text_2 },
                );
                if resp.clicked() && !active {
                    *current = opt;
                    changed = true;
                }
            }
        });
    changed
}

pub fn draw_primary_button(
    ui: &mut egui::Ui,
    label: &str,
    enabled: bool,
    c: ThemeColors,
) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::proportional(13.0),
        c.accent_text,
    );
    let size = Vec2::new(galley.size().x + 28.0, 32.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.hovered() && enabled {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let fill = if enabled { c.accent } else { c.border_strong };
    ui.painter().rect_filled(rect, CornerRadius::same(6), fill);
    ui.painter().galley(
        Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        c.accent_text,
    );
    resp
}

pub fn draw_ghost_button(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    c: ThemeColors,
) -> egui::Response {
    let text_col = if active { c.accent } else { c.text };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.5), text_col);
    let size = Vec2::new(galley.size().x + 22.0, 28.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let stroke_col = if active {
        c.accent
    } else if resp.hovered() {
        c.border_strong
    } else {
        c.border
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(6),
        c.surface,
        Stroke::new(1.0_f32, stroke_col), egui::StrokeKind::Middle,);
    ui.painter().galley(
        Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        text_col,
    );
    resp
}

pub fn draw_mini_pill(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    c: ThemeColors,
) -> egui::Response {
    let text_col = if active { c.accent } else { c.text_2 };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(11.0), text_col);
    let size = Vec2::new(galley.size().x + 14.0, 20.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.hovered() && ui.is_enabled() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let fill = if active { c.accent_soft } else { Color32::TRANSPARENT };
    let stroke_col = if active {
        c.accent
    } else if resp.hovered() {
        c.border_strong
    } else {
        c.border
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(1.0_f32, stroke_col), egui::StrokeKind::Middle,);
    ui.painter().galley(
        Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        text_col,
    );
    resp
}

pub fn draw_keycap_button(
    ui: &mut egui::Ui,
    label: &str,
    recording: bool,
    custom_enabled: bool,
    c: ThemeColors,
) -> egui::Response {
    let text_col = if recording {
        c.accent
    } else if custom_enabled {
        c.text
    } else {
        c.text_2
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::monospace(12.0), text_col);
    let size = Vec2::new((galley.size().x + 22.0).max(50.0), 26.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.hovered() && custom_enabled {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let fill = if recording { c.accent_soft } else { c.surface };
    let stroke_col = if recording {
        c.accent
    } else if resp.hovered() && custom_enabled {
        c.border_strong
    } else {
        c.border
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(5),
        fill,
        Stroke::new(1.0_f32, stroke_col), egui::StrokeKind::Middle,);
    ui.painter().galley(
        Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        text_col,
    );
    resp
}

pub fn text_action_link(
    ui: &mut egui::Ui,
    label: &str,
    normal_col: Color32,
    hover_col: Color32,
) -> egui::Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.0), normal_col);
    let (rect, resp) = ui.allocate_exact_size(galley.size(), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let col = if resp.hovered() { hover_col } else { normal_col };
    ui.painter().text(
        rect.left_center(),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.0),
        col,
    );
    resp
}
/// Below this width the window is treated as a phone: the side rail moves to a
/// bottom bar and the content margin shrinks.
///
/// Values are egui points, not pixels (a 1080p phone is ~400pt wide), and the
/// cutoff sits above a landscape phone (~800pt) so both orientations of a phone
/// get the compact chrome while a small laptop window keeps the rail.
pub const NARROW_BREAKPOINT: f32 = 900.0;
pub const CONTENT_MAX_WIDTH: f32 = 880.0;
pub const CONTENT_WIDE_MAX_WIDTH: f32 = 1320.0;
pub const TWO_COLUMN_BREAKPOINT: f32 = 1180.0;
pub const LAYOUT_GUTTER: f32 = 32.0;
pub const SECTION_SPACING: f32 = 28.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutPlan {
    pub columns: usize,
    pub content_width: f32,
    pub column_width: f32,
    pub side_margin: f32,
}

pub fn layout_for(available_width: f32) -> LayoutPlan {
    let avail = available_width.max(0.0);
    if avail >= TWO_COLUMN_BREAKPOINT {
        let content_width = avail.min(CONTENT_WIDE_MAX_WIDTH);
        let column_width = ((content_width - LAYOUT_GUTTER) * 0.5).max(200.0);
        let side_margin = ((avail - content_width) * 0.5).max(0.0);
        LayoutPlan {
            columns: 2,
            content_width,
            column_width,
            side_margin,
        }
    } else {
        let content_width = avail.min(CONTENT_MAX_WIDTH);
        let side_margin = ((avail - content_width) * 0.5).max(0.0);
        LayoutPlan {
            columns: 1,
            content_width,
            column_width: content_width,
            side_margin,
        }
    }
}

pub fn centered_content<R>(
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui, LayoutPlan) -> R,
) -> R {
    let plan = layout_for(ui.available_width());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        if plan.side_margin > 0.0 {
            ui.add_space(plan.side_margin);
        }
        ui.allocate_ui_with_layout(
            Vec2::new(plan.content_width, 0.0),
            Layout::top_down(Align::Min),
            |ui| add_contents(ui, plan),
        )
        .inner
    })
    .inner
}

#[cfg(test)]
mod layout_math_tests {
    use super::*;

    #[test]
    fn test_layout_for_breakpoints_and_centering() {
        for &w in &[800.0_f32, 1100.0, 1180.0, 1280.0, 1920.0, 2560.0, 3840.0] {
            let plan = layout_for(w);
            if w >= TWO_COLUMN_BREAKPOINT {
                assert_eq!(plan.columns, 2);
                assert!(plan.content_width <= CONTENT_WIDE_MAX_WIDTH);
                assert!((plan.column_width * 2.0 + LAYOUT_GUTTER - plan.content_width).abs() <= 1.0);
            } else {
                assert_eq!(plan.columns, 1);
                assert!(plan.content_width <= CONTENT_MAX_WIDTH);
                assert!((plan.column_width - plan.content_width).abs() <= 1.0);
            }
            let right_margin = w - plan.side_margin - plan.content_width;
            assert!((plan.side_margin - right_margin).abs() <= 1.0);
        }
    }
    #[test]
    fn narrow_phone_content_fits_within_window() {
        // A 1600x900 phone at 381 dpi is 378 points wide. Content must never be
        // laid out wider than the window, or every row is clipped on the right.
        // That is exactly what happened when the display density was applied
        // twice: the window was treated as 158 points and the content overflowed.
        for avail in [260.0_f32, 300.0, 320.0, 360.0, 378.0, 412.0, 480.0] {
            let plan = layout_for(avail);
            assert_eq!(
                plan.columns, 1,
                "phone width {avail} must stay single column"
            );
            assert!(
                plan.content_width <= avail + 0.5,
                "content {} wider than window {avail}",
                plan.content_width
            );
            assert!(plan.side_margin >= 0.0);
        }
    }

    #[test]
    fn mid_width_window_uses_full_content_width() {
        // A tablet in portrait (~600 pt) should use the space it has rather
        // than being clamped to a phone-sized column.
        let plan = layout_for(600.0);
        assert_eq!(plan.columns, 1);
        assert!((plan.content_width - 600.0).abs() < 0.5);
    }
}
