#![allow(dead_code, unused_imports)]
use eframe::egui::{self, Color32, FontData, FontDefinitions, FontFamily};
use std::sync::Arc;

pub fn setup_unicode_system_fonts(ctx: &egui::Context) {
    crate::gui::fonts::install_fonts(ctx);
}

fn is_arabic_letter(c: char) -> bool {
    matches!(c, '\u{0621}'..='\u{063A}' | '\u{0641}'..='\u{064A}' | '\u{0671}'..='\u{06D3}')
}

fn is_arabic_diacritic(c: char) -> bool {
    matches!(c, '\u{064B}'..='\u{065F}' | '\u{0670}' | '\u{0640}')
}

fn is_arabic_script_char(c: char) -> bool {
    is_arabic_letter(c) || is_arabic_diacritic(c) || matches!(c, '\u{0600}'..='\u{06FF}')
}

fn arabic_forms(ch: char) -> Option<(char, char, char, char)> {
    match ch {
        'ء' => Some(('\u{FE80}', '\u{FE80}', '\u{FE80}', '\u{FE80}')),
        'آ' => Some(('\u{FE81}', '\u{FE82}', '\u{FE81}', '\u{FE82}')),
        'أ' => Some(('\u{FE83}', '\u{FE84}', '\u{FE83}', '\u{FE84}')),
        'ؤ' => Some(('\u{FE85}', '\u{FE86}', '\u{FE85}', '\u{FE86}')),
        'إ' => Some(('\u{FE87}', '\u{FE88}', '\u{FE87}', '\u{FE88}')),
        'ئ' => Some(('\u{FE89}', '\u{FE8A}', '\u{FE8B}', '\u{FE8C}')),
        'ا' | 'ٱ' => Some(('\u{FE8D}', '\u{FE8E}', '\u{FE8D}', '\u{FE8E}')),
        'ب' => Some(('\u{FE8F}', '\u{FE90}', '\u{FE91}', '\u{FE92}')),
        'ة' => Some(('\u{FE93}', '\u{FE94}', '\u{FE93}', '\u{FE94}')),
        'ت' => Some(('\u{FE95}', '\u{FE96}', '\u{FE97}', '\u{FE98}')),
        'ث' => Some(('\u{FE99}', '\u{FE9A}', '\u{FE9B}', '\u{FE9C}')),
        'ج' => Some(('\u{FE9D}', '\u{FE9E}', '\u{FE9F}', '\u{FEA0}')),
        'ح' => Some(('\u{FEA1}', '\u{FEA2}', '\u{FEA3}', '\u{FEA4}')),
        'خ' => Some(('\u{FEA5}', '\u{FEA6}', '\u{FEA7}', '\u{FEA8}')),
        'د' => Some(('\u{FEA9}', '\u{FEAA}', '\u{FEA9}', '\u{FEAA}')),
        'ذ' => Some(('\u{FEAB}', '\u{FEAC}', '\u{FEAB}', '\u{FEAC}')),
        'ر' => Some(('\u{FEAD}', '\u{FEAE}', '\u{FEAD}', '\u{FEAE}')),
        'ز' => Some(('\u{FEAF}', '\u{FEB0}', '\u{FEAF}', '\u{FEB0}')),
        'س' => Some(('\u{FEB1}', '\u{FEB2}', '\u{FEB3}', '\u{FEB4}')),
        'ش' => Some(('\u{FEB5}', '\u{FEB6}', '\u{FEB7}', '\u{FEB8}')),
        'ص' => Some(('\u{FEB9}', '\u{FEBA}', '\u{FEBB}', '\u{FEBC}')),
        'ض' => Some(('\u{FEBD}', '\u{FEBE}', '\u{FEBF}', '\u{FEC0}')),
        'ط' => Some(('\u{FEC1}', '\u{FEC2}', '\u{FEC3}', '\u{FEC4}')),
        'ظ' => Some(('\u{FEC5}', '\u{FEC6}', '\u{FEC7}', '\u{FEC8}')),
        'ع' => Some(('\u{FEC9}', '\u{FECA}', '\u{FECB}', '\u{FECC}')),
        'غ' => Some(('\u{FECD}', '\u{FECE}', '\u{FECF}', '\u{FED0}')),
        'ف' => Some(('\u{FED1}', '\u{FED2}', '\u{FED3}', '\u{FED4}')),
        'ق' => Some(('\u{FED5}', '\u{FED6}', '\u{FED7}', '\u{FED8}')),
        'ك' | 'ک' => Some(('\u{FED9}', '\u{FEDA}', '\u{FEDB}', '\u{FEDC}')),
        'ل' => Some(('\u{FEDD}', '\u{FEDE}', '\u{FEDF}', '\u{FEE0}')),
        'م' => Some(('\u{FEE1}', '\u{FEE2}', '\u{FEE3}', '\u{FEE4}')),
        'ن' => Some(('\u{FEE5}', '\u{FEE6}', '\u{FEE7}', '\u{FEE8}')),
        'ه' => Some(('\u{FEE9}', '\u{FEEA}', '\u{FEEB}', '\u{FEEC}')),
        'و' => Some(('\u{FEED}', '\u{FEEE}', '\u{FEED}', '\u{FEEE}')),
        'ى' => Some(('\u{FEEF}', '\u{FEF0}', '\u{FEEF}', '\u{FEF0}')),
        'ي' | 'ی' => Some(('\u{FEF1}', '\u{FEF2}', '\u{FEF3}', '\u{FEF4}')),
        _ => None,
    }
}

fn connects_forward(ch: char) -> bool {
    is_arabic_letter(ch)
        && !matches!(
            ch,
            'ء' | 'آ' | 'أ' | 'ؤ' | 'إ' | 'ا' | 'ٱ' | 'ة' | 'د' | 'ذ' | 'ر' | 'ز' | 'و' | 'ى'
        )
}

fn connects_backward(ch: char) -> bool {
    is_arabic_letter(ch) && ch != 'ء'
}

fn lam_alef_ligature(alef: char, prev_connects: bool) -> Option<char> {
    match (alef, prev_connects) {
        ('آ', false) => Some('\u{FEF5}'),
        ('آ', true) => Some('\u{FEF6}'),
        ('أ', false) => Some('\u{FEF7}'),
        ('أ', true) => Some('\u{FEF8}'),
        ('إ', false) => Some('\u{FEF9}'),
        ('إ', true) => Some('\u{FEFA}'),
        ('ا' | 'ٱ', false) => Some('\u{FEFB}'),
        ('ا' | 'ٱ', true) => Some('\u{FEFC}'),
        _ => None,
    }
}

fn shape_arabic_word_logical(chars: &[char]) -> Vec<char> {
    let filtered: Vec<char> = chars
        .iter()
        .copied()
        .filter(|&c| !is_arabic_diacritic(c))
        .collect();
    let n = filtered.len();
    let mut shaped = Vec::with_capacity(n);
    let mut i = 0usize;
    while i < n {
        let ch = filtered[i];
        let prev_connects = if i > 0 {
            connects_forward(filtered[i - 1]) && connects_backward(ch)
        } else {
            false
        };

        if ch == 'ل' && i + 1 < n {
            if let Some(lig) = lam_alef_ligature(filtered[i + 1], prev_connects) {
                shaped.push(lig);
                i += 2;
                continue;
            }
        }

        let next_connects = if i + 1 < n {
            connects_forward(ch) && connects_backward(filtered[i + 1])
        } else {
            false
        };

        if let Some((iso, fin, ini, med)) = arabic_forms(ch) {
            let glyph = match (prev_connects, next_connects) {
                (false, false) => iso,
                (true, false) => fin,
                (false, true) => ini,
                (true, true) => med,
            };
            shaped.push(glyph);
        } else {
            shaped.push(ch);
        }
        i += 1;
    }
    shaped.reverse();
    shaped
}

fn mirror_bidi_bracket(ch: char) -> char {
    match ch {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        '«' => '»',
        '»' => '«',
        other => other,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BidiRunKind {
    RtlArabic,
    Ltr,
    Neutral,
}

fn classify_bidi_char(c: char) -> BidiRunKind {
    if is_arabic_script_char(c) || ('\u{FE70}'..='\u{FEFF}').contains(&c) {
        BidiRunKind::RtlArabic
    } else if c.is_ascii_alphanumeric() || matches!(c, '#' | '_' | '-' | '+' | '/' | ':' | '.') {
        BidiRunKind::Ltr
    } else {
        BidiRunKind::Neutral
    }
}

pub fn shape_arabic_for_egui(input: &str) -> String {
    if !input.chars().any(is_arabic_script_char) {
        return input.to_string();
    }
    if input.chars().any(|c| ('\u{FE70}'..='\u{FEFF}').contains(&c)) {
        return input.to_string();
    }

    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut runs: Vec<(BidiRunKind, Vec<char>)> = Vec::new();
    let mut idx = 0usize;
    while idx < len {
        let k = classify_bidi_char(chars[idx]);
        let start = idx;
        idx += 1;
        while idx < len && classify_bidi_char(chars[idx]) == k {
            idx += 1;
        }
        runs.push((k, chars[start..idx].to_vec()));
    }

    let mut shaped_runs: Vec<(BidiRunKind, String)> = Vec::with_capacity(runs.len());
    for (r_idx, (kind, slice)) in runs.iter().enumerate() {
        match kind {
            BidiRunKind::RtlArabic => {
                let shaped: String = shape_arabic_word_logical(slice).into_iter().collect();
                shaped_runs.push((BidiRunKind::RtlArabic, shaped));
            }
            BidiRunKind::Ltr => {
                let s: String = slice.iter().collect();
                shaped_runs.push((BidiRunKind::Ltr, s));
            }
            BidiRunKind::Neutral => {
                let prev_rtl = r_idx > 0 && runs[r_idx - 1].0 == BidiRunKind::RtlArabic;
                let next_rtl = r_idx + 1 < runs.len() && runs[r_idx + 1].0 == BidiRunKind::RtlArabic;
                if prev_rtl && next_rtl {
                    let mut rev_neutral: Vec<char> =
                        slice.iter().copied().map(mirror_bidi_bracket).collect();
                    rev_neutral.reverse();
                    shaped_runs.push((BidiRunKind::RtlArabic, rev_neutral.into_iter().collect()));
                } else {
                    let s: String = slice.iter().collect();
                    shaped_runs.push((BidiRunKind::Neutral, s));
                }
            }
        }
    }

    let mut merged: Vec<(BidiRunKind, String)> = Vec::new();
    for (k, text) in shaped_runs {
        if let Some((last_k, last_txt)) = merged.last_mut() {
            if *last_k == BidiRunKind::RtlArabic && k == BidiRunKind::RtlArabic {
                let combined = format!("{text}{last_txt}");
                *last_txt = combined;
                continue;
            }
        }
        merged.push((k, text));
    }

    let mut out = String::with_capacity(input.len() + 8);
    for (_, text) in merged {
        out.push_str(&text);
    }
    out
}

pub fn pretty_game_title(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "cs2" | "counter-strike 2" | "csgo" => "CS2".to_string(),
        "valorant" => "Valorant".to_string(),
        "lol" | "league_of_legends" | "league of legends" => "League of Legends".to_string(),
        "dota2" | "dota 2" => "Dota 2".to_string(),
        "overwatch2" | "overwatch 2" => "Overwatch 2".to_string(),
        "apex_legends" | "apex legends" | "apex" => "Apex Legends".to_string(),
        "rocket_league" | "rocket league" => "Rocket League".to_string(),
        "rainbow_six_siege" | "rainbow six siege" | "rainbow six" | "r6" => {
            "Rainbow Six Siege".to_string()
        }
        "fortnite" => "Fortnite".to_string(),
        "pubg" => "PUBG".to_string(),
        "warzone" | "cod" => "Warzone".to_string(),
        "fc26" | "fc27" | "ea sports fc" | "fifa" => "EA Sports FC".to_string(),
        "efootball" => "eFootball".to_string(),
        "the_finals" | "the finals" => "THE FINALS".to_string(),
        "marvel_rivals" | "marvel rivals" => "Marvel Rivals".to_string(),
        "deadlock" => "Deadlock".to_string(),
        other => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                "Unknown".to_string()
            } else {
                other.to_uppercase()
            }
        }
    }
}

pub fn game_indicator_color(game: &str) -> Color32 {
    match game.trim().to_lowercase().as_str() {
        "valorant" => Color32::from_rgb(250, 68, 84),
        "cs2" | "counter-strike 2" => Color32::from_rgb(132, 204, 22),
        "league of legends" | "lol" | "league_of_legends" => Color32::from_rgb(56, 189, 248),
        "overwatch 2" | "overwatch2" => Color32::from_rgb(249, 115, 22),
        "apex legends" | "apex" | "apex_legends" => Color32::from_rgb(220, 38, 38),
        "rocket league" | "rocket_league" => Color32::from_rgb(59, 130, 246),
        "dota 2" | "dota2" => Color32::from_rgb(239, 68, 68),
        "fortnite" => Color32::from_rgb(168, 85, 247),
        "ea sports fc" | "fc26" | "fc27" | "efootball" => Color32::from_rgb(16, 185, 129),
        "rainbow six" | "rainbow six siege" | "rainbow_six_siege" => {
            Color32::from_rgb(234, 179, 8)
        }
        _ => Color32::from_rgb(156, 163, 175),
    }
}


pub fn is_supported_ui_char(c: char) -> bool {
    if c.is_ascii() {
        return true;
    }
    let cp = c as u32;
    if (0x00A0..=0x024F).contains(&cp)
        || (0x0600..=0x06FF).contains(&cp)
        || (0xFE70..=0xFEFF).contains(&cp)
        || matches!(cp, 0x2013 | 0x2014 | 0x2026 | 0x2190 | 0x2192 | 0x00B7)
    {
        return true;
    }
    false
}

pub fn find_unsupported_ui_glyphs(text: &str) -> Vec<char> {
    let mut bad = Vec::new();
    for ch in text.chars() {
        if !is_supported_ui_char(ch) && !bad.contains(&ch) {
            bad.push(ch);
        }
    }
    bad
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_uax9_arabic_shaping_preserves_ltr_tags_and_shapes_rtl_runs() {
        assert_eq!(shape_arabic_for_egui("PlayerOne#1234"), "PlayerOne#1234");

        let riot_tag = shape_arabic_for_egui("محمد#1234");
        assert!(riot_tag.ends_with("#1234"));
        assert!(riot_tag.chars().any(|c| ('\u{FE70}'..='\u{FEFF}').contains(&c)));

        let mixed = shape_arabic_for_egui("Ahmed_أحمد99");
        assert!(mixed.starts_with("Ahmed_"));
        assert!(mixed.ends_with("99"));
        assert!(mixed.chars().any(|c| ('\u{FE70}'..='\u{FEFF}').contains(&c)));

        let parens = shape_arabic_for_egui("أحمد (Player)");
        assert!(parens.contains("(Player)"));

        let pure_ar = shape_arabic_for_egui("سلام");
        assert_eq!(pure_ar.chars().count(), 3);
        assert!(pure_ar.contains('\u{FEFC}') || pure_ar.contains('\u{FEFB}'));
    }

    #[test]
    fn test_ui_glyph_coverage_rejects_tofu_dingbats_and_private_use() {
        let valid_labels = [
            "Idle — waiting for game",
            "Settings -> Privacy -> Share anonymous stats",
            "Val_ace_100 · 0:25",
            "Split (S)",
            "Delete Selected",
            "Restore Selected",
            "LIVE: Valorant",
            "محمد#1234",
        ];
        for lbl in valid_labels {
            let shaped = shape_arabic_for_egui(lbl);
            let missing = find_unsupported_ui_glyphs(&shaped);
            assert!(
                missing.is_empty(),
                "unexpected unsupported glyph in {lbl}: {missing:?}"
            );
        }
        assert!(!find_unsupported_ui_glyphs("\u{E000}\u{1F5D1}").is_empty());
    }
}