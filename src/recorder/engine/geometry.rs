use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl Size {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn right(self) -> i32 {
        self.x + self.width as i32
    }

    pub const fn bottom(self) -> i32 {
        self.y + self.height as i32
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScaleMode {
    #[default]
    PreserveAspectFit,
    FixedCanvas,
    Native,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputPlan {
    pub encode: Size,
    pub dest_rect: Rect,
    pub source_rect: Rect,
    pub letterbox: bool,
}

fn align_down(val: u32, alignment: u32) -> u32 {
    let a = alignment.max(2);
    let aligned = (val / a) * a;
    aligned.max(a).max(64)
}

fn align_even_down(val: u32) -> u32 {
    (val & !1).max(2)
}

pub fn plan_output(source: Size, max_box: Size, mode: ScaleMode, alignment: u32) -> OutputPlan {
    let src_w = source.width.max(64);
    let src_h = source.height.max(64);
    let box_w = align_down(max_box.width.max(64), alignment);
    let box_h = align_down(max_box.height.max(64), alignment);
    let source_rect = Rect::new(0, 0, src_w, src_h);

    match mode {
        ScaleMode::Native => {
            let enc_w = align_down(src_w, alignment);
            let enc_h = align_down(src_h, alignment);
            OutputPlan {
                encode: Size::new(enc_w, enc_h),
                dest_rect: Rect::new(0, 0, enc_w, enc_h),
                source_rect,
                letterbox: false,
            }
        }
        ScaleMode::PreserveAspectFit => {
            let scale_w = (box_w as f64) / (src_w as f64);
            let scale_h = (box_h as f64) / (src_h as f64);
            let scale = scale_w.min(scale_h).min(1.0);
            let scaled_w = ((src_w as f64) * scale).floor() as u32;
            let scaled_h = ((src_h as f64) * scale).floor() as u32;
            let enc_w = align_down(scaled_w.min(box_w), alignment);
            let enc_h = align_down(scaled_h.min(box_h), alignment);
            OutputPlan {
                encode: Size::new(enc_w, enc_h),
                dest_rect: Rect::new(0, 0, enc_w, enc_h),
                source_rect,
                letterbox: false,
            }
        }
        ScaleMode::FixedCanvas => {
            let scale_w = (box_w as f64) / (src_w as f64);
            let scale_h = (box_h as f64) / (src_h as f64);
            let scale = scale_w.min(scale_h);
            let fit_w = align_even_down((((src_w as f64) * scale).round() as u32).min(box_w));
            let fit_h = align_even_down((((src_h as f64) * scale).round() as u32).min(box_h));
            let off_x = ((box_w.saturating_sub(fit_w)) / 2) as i32;
            let off_y = ((box_h.saturating_sub(fit_h)) / 2) as i32;
            let letterbox = fit_w < box_w || fit_h < box_h;
            OutputPlan {
                encode: Size::new(box_w, box_h),
                dest_rect: Rect::new(off_x, off_y, fit_w, fit_h),
                source_rect,
                letterbox,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preserve_aspect_fit_never_upscales_and_keeps_aspect() {
        let box_1080 = Size::new(1920, 1080);

        let p_5_4 = plan_output(Size::new(1280, 1024), box_1080, ScaleMode::PreserveAspectFit, 2);
        assert_eq!(p_5_4.encode, Size::new(1280, 1024));
        assert!(!p_5_4.letterbox);

        let p_21_9 = plan_output(Size::new(2560, 1080), box_1080, ScaleMode::PreserveAspectFit, 2);
        assert_eq!(p_21_9.encode, Size::new(1920, 810));
        assert!(!p_21_9.letterbox);

        let p_4k = plan_output(Size::new(3840, 2160), box_1080, ScaleMode::PreserveAspectFit, 2);
        assert_eq!(p_4k.encode, Size::new(1920, 1080));

        let p_xga = plan_output(Size::new(1024, 768), box_1080, ScaleMode::PreserveAspectFit, 2);
        assert_eq!(p_xga.encode, Size::new(1024, 768));

        let p_wxga = plan_output(Size::new(1366, 768), box_1080, ScaleMode::PreserveAspectFit, 2);
        assert_eq!(p_wxga.encode, Size::new(1366, 768));

        let p_odd = plan_output(Size::new(1281, 1025), box_1080, ScaleMode::PreserveAspectFit, 2);
        assert_eq!(p_odd.encode, Size::new(1280, 1024));
    }

    #[test]
    fn test_fixed_canvas_pillarbox_centers_without_stretch() {
        let plan = plan_output(
            Size::new(1280, 1024),
            Size::new(1920, 1080),
            ScaleMode::FixedCanvas,
            2,
        );
        assert_eq!(plan.encode, Size::new(1920, 1080));
        assert!(plan.letterbox);
        assert_eq!(plan.dest_rect, Rect::new(285, 0, 1350, 1080));

        let src_ar = 1280.0 / 1024.0;
        let dst_ar = (plan.dest_rect.width as f64) / (plan.dest_rect.height as f64);
        assert!(((dst_ar - src_ar) / src_ar).abs() < 0.001);
    }

    #[test]
    fn test_property_random_sizes_preserve_aspect_and_even_bounds() {
        let mut seed: u64 = 0xD1B5_4A32_D192_ED03;
        let mut next_u32 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u32
        };
        let box_1080 = Size::new(1920, 1080);

        for _ in 0..200 {
            let w = 320 + (next_u32() % 3520);
            let h = 240 + (next_u32() % 1920);
            let src = Size::new(w, h);
            let plan = plan_output(src, box_1080, ScaleMode::PreserveAspectFit, 2);
            assert_eq!(plan.encode.width % 2, 0);
            assert_eq!(plan.encode.height % 2, 0);
            assert!(plan.encode.width <= box_1080.width);
            assert!(plan.encode.height <= box_1080.height);

            let src_ar = (src.width as f64) / (src.height as f64);
            let dst_ar = (plan.dest_rect.width as f64) / (plan.dest_rect.height as f64);
            assert!(((dst_ar - src_ar) / src_ar).abs() < 0.02);
        }
    }
}
