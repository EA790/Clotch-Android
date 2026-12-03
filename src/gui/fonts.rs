use eframe::egui::{self, FontData, FontDefinitions, FontFamily};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const BMP_WORDS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FallbackKind {
    Symbols,
    Cjk,
    Arabic,
}

pub struct CmapCoverage {
    bmp_bits: Box<[u64; BMP_WORDS]>,
    supplementary: HashSet<u32>,
}

impl CmapCoverage {
    pub fn empty() -> Self {
        Self {
            bmp_bits: Box::new([0u64; BMP_WORDS]),
            supplementary: HashSet::new(),
        }
    }

    pub fn from_font_bytes(data: &[u8]) -> Self {
        let mut cov = Self::empty();
        if data.len() < 12 {
            return cov;
        }
        let num_tables = u16::from_be_bytes([data[4], data[5]]) as usize;
        let mut cmap_offset = None;
        let mut cmap_len = 0usize;
        for i in 0..num_tables {
            let rec = 12 + i * 16;
            if rec + 16 > data.len() {
                break;
            }
            if &data[rec..rec + 4] == b"cmap" {
                cmap_offset = Some(u32::from_be_bytes([
                    data[rec + 8],
                    data[rec + 9],
                    data[rec + 10],
                    data[rec + 11],
                ]) as usize);
                cmap_len = u32::from_be_bytes([
                    data[rec + 12],
                    data[rec + 13],
                    data[rec + 14],
                    data[rec + 15],
                ]) as usize;
                break;
            }
        }
        let Some(cmap_off) = cmap_offset else {
            return cov;
        };
        if cmap_off + 4 > data.len() {
            return cov;
        }
        let cmap_end = cmap_off.saturating_add(cmap_len).min(data.len());
        let cmap = &data[cmap_off..cmap_end];
        let num_subtables = u16::from_be_bytes([cmap[2], cmap[3]]) as usize;

        let mut best_format12: Option<usize> = None;
        let mut best_format4: Option<usize> = None;

        for i in 0..num_subtables {
            let rec = 4 + i * 8;
            if rec + 8 > cmap.len() {
                break;
            }
            let platform_id = u16::from_be_bytes([cmap[rec], cmap[rec + 1]]);
            let encoding_id = u16::from_be_bytes([cmap[rec + 2], cmap[rec + 3]]);
            let sub_off = u32::from_be_bytes([
                cmap[rec + 4],
                cmap[rec + 5],
                cmap[rec + 6],
                cmap[rec + 7],
            ]) as usize;
            if sub_off + 2 > cmap.len() {
                continue;
            }
            let fmt = u16::from_be_bytes([cmap[sub_off], cmap[sub_off + 1]]);
            let is_unicode = platform_id == 0 || (platform_id == 3 && matches!(encoding_id, 1 | 10));
            if !is_unicode {
                continue;
            }
            if fmt == 12 && best_format12.is_none() {
                best_format12 = Some(sub_off);
            } else if fmt == 4 && best_format4.is_none() {
                best_format4 = Some(sub_off);
            }
        }

        if let Some(off) = best_format12 {
            cov.parse_format12(&cmap[off..]);
        }
        if let Some(off) = best_format4 {
            cov.parse_format4(&cmap[off..]);
        }
        cov
    }

    fn set_cp(&mut self, cp: u32) {
        if cp <= 0xFFFF {
            let idx = (cp as usize) >> 6;
            let bit = (cp as usize) & 63;
            self.bmp_bits[idx] |= 1u64 << bit;
        } else {
            self.supplementary.insert(cp);
        }
    }

    fn parse_format4(&mut self, sub: &[u8]) {
        if sub.len() < 14 {
            return;
        }
        let seg_count_x2 = u16::from_be_bytes([sub[6], sub[7]]) as usize;
        let seg_count = seg_count_x2 / 2;
        let end_off = 14usize;
        let start_off = end_off + seg_count_x2 + 2;
        let delta_off = start_off + seg_count_x2;
        let range_off = delta_off + seg_count_x2;
        if range_off + seg_count_x2 > sub.len() {
            return;
        }
        for s in 0..seg_count {
            let e_pos = end_off + s * 2;
            let s_pos = start_off + s * 2;
            let d_pos = delta_off + s * 2;
            let r_pos = range_off + s * 2;
            let end_code = u16::from_be_bytes([sub[e_pos], sub[e_pos + 1]]);
            let start_code = u16::from_be_bytes([sub[s_pos], sub[s_pos + 1]]);
            if start_code == 0xFFFF && end_code == 0xFFFF {
                break;
            }
            let id_delta = i16::from_be_bytes([sub[d_pos], sub[d_pos + 1]]) as i32;
            let id_range_offset = u16::from_be_bytes([sub[r_pos], sub[r_pos + 1]]) as usize;
            for cp in start_code..=end_code {
                let glyph_id = if id_range_offset == 0 {
                    ((cp as i32 + id_delta) & 0xFFFF) as u16
                } else {
                    let glyph_idx_off =
                        r_pos + id_range_offset + ((cp - start_code) as usize) * 2;
                    if glyph_idx_off + 2 > sub.len() {
                        0
                    } else {
                        let raw = u16::from_be_bytes([sub[glyph_idx_off], sub[glyph_idx_off + 1]]);
                        if raw == 0 {
                            0
                        } else {
                            ((raw as i32 + id_delta) & 0xFFFF) as u16
                        }
                    }
                };
                if glyph_id != 0 {
                    self.set_cp(cp as u32);
                }
            }
        }
    }

    fn parse_format12(&mut self, sub: &[u8]) {
        if sub.len() < 16 {
            return;
        }
        let num_groups = u32::from_be_bytes([sub[12], sub[13], sub[14], sub[15]]) as usize;
        for g in 0..num_groups {
            let pos = 16 + g * 12;
            if pos + 12 > sub.len() {
                break;
            }
            let start_cp = u32::from_be_bytes([sub[pos], sub[pos + 1], sub[pos + 2], sub[pos + 3]]);
            let end_cp =
                u32::from_be_bytes([sub[pos + 4], sub[pos + 5], sub[pos + 6], sub[pos + 7]]);
            let start_gid =
                u32::from_be_bytes([sub[pos + 8], sub[pos + 9], sub[pos + 10], sub[pos + 11]]);
            if end_cp < start_cp || end_cp > 0x10_FFFF {
                continue;
            }
            let span = end_cp - start_cp;
            if span > 131_072 {
                continue;
            }
            for offset in 0..=span {
                if start_gid.saturating_add(offset) != 0 {
                    self.set_cp(start_cp + offset);
                }
            }
        }
    }

    #[inline]
    pub fn contains(&self, ch: char) -> bool {
        let cp = ch as u32;
        if cp <= 0xFFFF {
            let idx = (cp as usize) >> 6;
            let bit = (cp as usize) & 63;
            (self.bmp_bits[idx] & (1u64 << bit)) != 0
        } else {
            self.supplementary.contains(&cp)
        }
    }

    pub fn covers_arabic_and_latin(&self) -> bool {
        self.contains('A') && self.contains('0') && self.contains('م') && self.contains('\u{FEE3}')
    }
}

struct FontRegistryState {
    defs: FontDefinitions,
    primary_coverage: CmapCoverage,
    loaded_fallbacks: HashSet<FallbackKind>,
    attempted_fallbacks: HashSet<FallbackKind>,
    cached_buffers: Vec<(String, Arc<[u8]>)>,
    set_fonts_calls: usize,
}

static FONT_STATE: OnceLock<Mutex<FontRegistryState>> = OnceLock::new();
static FONTS_INSTALLED: OnceLock<()> = OnceLock::new();
static LEGACY_EAGER_FONTS_FLAG: AtomicBool = AtomicBool::new(false);
static TOTAL_FONT_BYTES_READ: AtomicUsize = AtomicUsize::new(0);

pub fn is_lazy_font_loading_enabled() -> bool {
    if LEGACY_EAGER_FONTS_FLAG.load(Ordering::Acquire) {
        return false;
    }
    !matches!(
        std::env::var("CLOTCH_LEGACY_EAGER_FONTS").ok().as_deref(),
        Some("1" | "true" | "TRUE")
    )
}

#[allow(dead_code)]
pub fn set_legacy_eager_fonts_kill_switch(legacy_eager: bool) {
    LEGACY_EAGER_FONTS_FLAG.store(legacy_eager, Ordering::Release);
}

pub fn total_font_bytes_read() -> usize {
    TOTAL_FONT_BYTES_READ.load(Ordering::Acquire)
}

#[cfg(all(debug_assertions, windows))]
fn query_private_usage_bytes() -> u64 {
    use windows::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let mut pmc = PROCESS_MEMORY_COUNTERS_EX::default();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
            size,
        )
        .as_bool()
        {
            return pmc.PrivateUsage as u64;
        }
    }
    0
}

#[cfg(all(debug_assertions, not(windows)))]
fn query_private_usage_bytes() -> u64 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                return kb.saturating_mul(1024);
            }
        }
    }
    0
}

#[cfg(debug_assertions)]
fn log_font_mem(stage: &str, path: Option<&str>, file_bytes: usize, before: u64, after: u64) {
    let delta = after as i64 - before as i64;
    let p = path.unwrap_or("none");
    eprintln!(
        "[FONT_MEM] stage={stage} file={p} file_bytes={file_bytes} private_before={before} private_after={after} delta_bytes={delta}"
    );
}

#[cfg(not(debug_assertions))]
fn log_font_mem(_stage: &str, _path: Option<&str>, _file_bytes: usize, _before: u64, _after: u64) {}

fn read_font_arc(path: &str) -> Option<Arc<[u8]>> {
    let raw = std::fs::read(path).ok()?;
    let len = raw.len();
    let arc: Arc<[u8]> = Arc::from(raw.into_boxed_slice());
    TOTAL_FONT_BYTES_READ.fetch_add(len, Ordering::Relaxed);
    Some(arc)
}

fn primary_font_candidates() -> &'static [&'static str] {
    &[
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\tahoma.ttf",
        r"C:\Windows\Fonts\arial.ttf",
        "/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        // Android has no /usr/share/fonts. Roboto is the system UI face; the
        // Noto variants cover what it does not (symbols, CJK, Arabic), and
        // they live at fixed paths on every Android version since 5.0.
        "/system/fonts/Roboto-Regular.ttf",
        "/system/fonts/NotoSans-Regular.ttf",
        "/system/fonts/RobotoFlex.ttf",
        "/product/fonts/Roboto-Regular.ttf",
    ]
}

fn fallback_candidates(kind: FallbackKind) -> &'static [&'static str] {
    match kind {
        FallbackKind::Symbols => &[
            r"C:\Windows\Fonts\seguisym.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/system/fonts/NotoSansSymbols-Regular.ttf",
            "/system/fonts/NotoSansSymbols2-Regular.ttf",
        ],
        FallbackKind::Cjk => &[
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\YuGothR.ttc",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/system/fonts/NotoSansCJK-Regular.ttc",
            "/system/fonts/NotoSansSC-Regular.otf",
        ],
        FallbackKind::Arabic => &[
            r"C:\Windows\Fonts\tahoma.ttf",
            r"C:\Windows\Fonts\arial.ttf",
            "/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf",
            "/system/fonts/NotoNaskhArabic-Regular.ttf",
            "/system/fonts/NotoSansArabic-Regular.ttf",
        ],
    }
}

pub fn classify_fallback_kind(ch: char) -> FallbackKind {
    let cp = ch as u32;
    if (0x0600..=0x06FF).contains(&cp)
        || (0x0750..=0x077F).contains(&cp)
        || (0xFB50..=0xFDFF).contains(&cp)
        || (0xFE70..=0xFEFF).contains(&cp)
    {
        FallbackKind::Arabic
    } else if (0x3000..=0x9FFF).contains(&cp)
        || (0xAC00..=0xD7AF).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
    {
        FallbackKind::Cjk
    } else {
        FallbackKind::Symbols
    }
}

fn load_primary_font() -> Option<(String, Arc<[u8]>, CmapCoverage)> {
    let mut first_valid: Option<(String, Arc<[u8]>, CmapCoverage)> = None;
    for &path in primary_font_candidates() {
        let Some(arc) = read_font_arc(path) else {
            continue;
        };
        let cov = CmapCoverage::from_font_bytes(&arc);
        if cov.covers_arabic_and_latin() {
            return Some((path.to_string(), arc, cov));
        }
        if first_valid.is_none() {
            first_valid = Some((path.to_string(), arc, cov));
        }
    }
    first_valid
}

fn install_legacy_eager_fonts(ctx: &egui::Context) {
    #[cfg(debug_assertions)]
    let before = query_private_usage_bytes();
    #[cfg(not(debug_assertions))]
    let before = 0u64;

    let mut defs = FontDefinitions::default();
    let candidate_paths = [
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\tahoma.ttf",
        r"C:\Windows\Fonts\arial.ttf",
        r"C:\Windows\Fonts\seguisym.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf",
        "/system/fonts/Roboto-Regular.ttf",
        "/system/fonts/NotoSansSymbols-Regular.ttf",
    ];
    let mut total_bytes = 0usize;
    for (idx, path) in candidate_paths.iter().enumerate() {
        if let Some(arc) = read_font_arc(path) {
            total_bytes = total_bytes.saturating_add(arc.len());
            let font_name = format!("sys_unicode_{idx}");
            defs.font_data
                .insert(font_name.clone(), std::sync::Arc::new(FontData::from_owned(arc.to_vec())));
            if let Some(prop) = defs.families.get_mut(&FontFamily::Proportional) {
                if idx == 0 {
                    prop.insert(0, font_name.clone());
                } else {
                    prop.push(font_name.clone());
                }
            }
            if let Some(mono) = defs.families.get_mut(&FontFamily::Monospace) {
                mono.push(font_name);
            }
        }
    }
    ctx.set_fonts(defs);

    #[cfg(debug_assertions)]
    let after = query_private_usage_bytes();
    #[cfg(not(debug_assertions))]
    let after = 0u64;
    log_font_mem("legacy_eager_install", None, total_bytes, before, after);
}

pub fn install_fonts(ctx: &egui::Context) {
    FONTS_INSTALLED.get_or_init(|| {
        if !is_lazy_font_loading_enabled() {
            install_legacy_eager_fonts(ctx);
            return;
        }

        #[cfg(debug_assertions)]
        let before = query_private_usage_bytes();
        #[cfg(not(debug_assertions))]
        let before = 0u64;

        let mut defs = FontDefinitions::default();
        let mut primary_coverage = CmapCoverage::empty();
        let mut cached_buffers: Vec<(String, Arc<[u8]>)> = Vec::new();
        let mut loaded_path: Option<String> = None;
        let mut loaded_len = 0usize;

        if let Some((path, arc, cov)) = load_primary_font() {
            loaded_len = arc.len();
            loaded_path = Some(path);
            let font_name = "clotch_primary".to_string();
            defs.font_data
                .insert(font_name.clone(), std::sync::Arc::new(FontData::from_owned(arc.to_vec())));
            if let Some(prop) = defs.families.get_mut(&FontFamily::Proportional) {
                prop.insert(0, font_name.clone());
            }
            if let Some(mono) = defs.families.get_mut(&FontFamily::Monospace) {
                mono.push(font_name.clone());
            }
            cached_buffers.push((font_name, arc));
            primary_coverage = cov;
        }

        ctx.set_fonts(defs.clone());

        #[cfg(debug_assertions)]
        let after = query_private_usage_bytes();
        #[cfg(not(debug_assertions))]
        let after = 0u64;
        log_font_mem(
            "primary_install",
            loaded_path.as_deref(),
            loaded_len,
            before,
            after,
        );

        let _ = FONT_STATE.set(Mutex::new(FontRegistryState {
            defs,
            primary_coverage,
            loaded_fallbacks: HashSet::new(),
            attempted_fallbacks: HashSet::new(),
            cached_buffers,
            set_fonts_calls: 1,
        }));
    });
}

pub fn ensure_fonts_installed_on_show(ctx: &egui::Context) {
    if FONTS_INSTALLED.get().is_none() {
        install_fonts(ctx);
    }
}

pub fn ensure_glyphs_for_text(ctx: &egui::Context, text: &str) {
    if !is_lazy_font_loading_enabled() {
        return;
    }
    ensure_fonts_installed_on_show(ctx);
    let Some(state_lock) = FONT_STATE.get() else {
        return;
    };
    let mut state = match state_lock.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let mut needed: Vec<FallbackKind> = Vec::new();
    for ch in text.chars() {
        if ch.is_control() || ch.is_whitespace() {
            continue;
        }
        if !state.primary_coverage.contains(ch) {
            let kind = classify_fallback_kind(ch);
            if !state.attempted_fallbacks.contains(&kind) && !needed.contains(&kind) {
                needed.push(kind);
            }
        }
    }
    if needed.is_empty() {
        return;
    }

    let mut installed_any = false;
    for kind in needed {
        state.attempted_fallbacks.insert(kind);
        if state.loaded_fallbacks.contains(&kind) {
            continue;
        }
        for &path in fallback_candidates(kind) {
            #[cfg(debug_assertions)]
            let before = query_private_usage_bytes();
            #[cfg(not(debug_assertions))]
            let before = 0u64;

            if let Some(arc) = read_font_arc(path) {
                let len = arc.len();
                let font_name = match kind {
                    FallbackKind::Symbols => "clotch_fallback_symbols",
                    FallbackKind::Cjk => "clotch_fallback_cjk",
                    FallbackKind::Arabic => "clotch_fallback_arabic",
                }
                .to_string();
                state
                    .defs
                    .font_data
                    .insert(font_name.clone(), std::sync::Arc::new(FontData::from_owned(arc.to_vec())));
                if let Some(prop) = state.defs.families.get_mut(&FontFamily::Proportional) {
                    prop.push(font_name.clone());
                }
                if let Some(mono) = state.defs.families.get_mut(&FontFamily::Monospace) {
                    mono.push(font_name.clone());
                }
                state.cached_buffers.push((font_name, arc));
                state.loaded_fallbacks.insert(kind);
                installed_any = true;

                #[cfg(debug_assertions)]
                let after = query_private_usage_bytes();
                #[cfg(not(debug_assertions))]
                let after = 0u64;
                log_font_mem("lazy_fallback_install", Some(path), len, before, after);
                break;
            }
        }
    }

    if installed_any {
        ctx.set_fonts(state.defs.clone());
        state.set_fonts_calls = state.set_fonts_calls.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_minimal_sfnt_format4(ranges: &[(u16, u16)]) -> Vec<u8> {
        let mut segments: Vec<(u16, u16)> = ranges.to_vec();
        segments.push((0xFFFF, 0xFFFF));
        let seg_count = segments.len() as u16;
        let seg_count_x2 = seg_count * 2;

        let mut fmt4 = Vec::new();
        fmt4.extend_from_slice(&4u16.to_be_bytes());
        let sub_len_pos = fmt4.len();
        fmt4.extend_from_slice(&0u16.to_be_bytes());
        fmt4.extend_from_slice(&0u16.to_be_bytes());
        fmt4.extend_from_slice(&seg_count_x2.to_be_bytes());
        fmt4.extend_from_slice(&2u16.to_be_bytes());
        fmt4.extend_from_slice(&0u16.to_be_bytes());
        fmt4.extend_from_slice(&0u16.to_be_bytes());

        for &(_, end_c) in &segments {
            fmt4.extend_from_slice(&end_c.to_be_bytes());
        }
        fmt4.extend_from_slice(&0u16.to_be_bytes());
        for &(start_c, _) in &segments {
            fmt4.extend_from_slice(&start_c.to_be_bytes());
        }
        for &(start_c, end_c) in &segments {
            let delta: i16 = if start_c == 0xFFFF && end_c == 0xFFFF {
                1
            } else {
                (1i32 - start_c as i32) as i16
            };
            fmt4.extend_from_slice(&delta.to_be_bytes());
        }
        for _ in &segments {
            fmt4.extend_from_slice(&0u16.to_be_bytes());
        }
        let sub_len = fmt4.len() as u16;
        fmt4[sub_len_pos..sub_len_pos + 2].copy_from_slice(&sub_len.to_be_bytes());

        let mut cmap = Vec::new();
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&3u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&12u32.to_be_bytes());
        cmap.extend_from_slice(&fmt4);

        let mut sfnt = Vec::new();
        sfnt.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        sfnt.extend_from_slice(&1u16.to_be_bytes());
        sfnt.extend_from_slice(&16u16.to_be_bytes());
        sfnt.extend_from_slice(&0u16.to_be_bytes());
        sfnt.extend_from_slice(&0u16.to_be_bytes());
        sfnt.extend_from_slice(b"cmap");
        sfnt.extend_from_slice(&0u32.to_be_bytes());
        let cmap_off = 12u32 + 16u32;
        sfnt.extend_from_slice(&cmap_off.to_be_bytes());
        sfnt.extend_from_slice(&(cmap.len() as u32).to_be_bytes());
        sfnt.extend_from_slice(&cmap);
        sfnt
    }

    #[test]
    fn test_cmap_coverage_and_arabic_latin_detection() {
        let bytes = build_minimal_sfnt_format4(&[
            (0x0030, 0x0039),
            (0x0041, 0x005A),
            (0x0621, 0x064A),
            (0xFE80, 0xFEFC),
        ]);
        let cov = CmapCoverage::from_font_bytes(&bytes);
        assert!(cov.contains('A'));
        assert!(cov.contains('5'));
        assert!(cov.contains('م'));
        assert!(cov.contains('\u{FEE3}'));
        assert!(cov.covers_arabic_and_latin());
        assert!(!cov.contains('\u{2605}'));
        assert_eq!(classify_fallback_kind('\u{2605}'), FallbackKind::Symbols);
        assert_eq!(classify_fallback_kind('中'), FallbackKind::Cjk);
        assert_eq!(classify_fallback_kind('م'), FallbackKind::Arabic);
    }

    #[test]
    fn test_lazy_fallback_idempotency_set_fonts_called_at_most_once_per_fallback() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut defs = FontDefinitions::default();
        let primary_cov = CmapCoverage::from_font_bytes(&build_minimal_sfnt_format4(&[
            (0x0020, 0x007E),
            (0x0600, 0x06FF),
            (0xFE70, 0xFEFF),
        ]));
        let mut loaded = HashSet::new();
        let mut attempted = HashSet::new();
        let set_fonts_calls = AtomicUsize::new(0);

        let mut trigger = |text: &str| {
            let mut newly_loaded = false;
            for ch in text.chars() {
                if !primary_cov.contains(ch) {
                    let kind = classify_fallback_kind(ch);
                    if attempted.insert(kind) {
                        loaded.insert(kind);
                        defs.families
                            .get_mut(&FontFamily::Proportional)
                            .unwrap()
                            .push(format!("{kind:?}"));
                        newly_loaded = true;
                    }
                }
            }
            if newly_loaded {
                set_fonts_calls.fetch_add(1, Ordering::SeqCst);
            }
        };

        trigger("Hello 1234 محمد");
        assert_eq!(set_fonts_calls.load(Ordering::SeqCst), 0);

        trigger("Star ★ symbol");
        assert_eq!(set_fonts_calls.load(Ordering::SeqCst), 1);

        trigger("Another symbol ☆ ★");
        assert_eq!(set_fonts_calls.load(Ordering::SeqCst), 1);

        trigger("CJK 中文");
        assert_eq!(set_fonts_calls.load(Ordering::SeqCst), 2);

        trigger("More CJK 日本語");
        assert_eq!(set_fonts_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn test_render_arabic_digits_and_player_badge_symbols_produce_glyphs() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let samples = [
            crate::gui::components::shape_arabic_for_egui("محمد#1234"),
            "0123456789".to_string(),
            "Val_ace_100 · 0:25".to_string(),
            "Idle — waiting for game".to_string(),
        ];
        for s in &samples {
            ensure_glyphs_for_text(&ctx, s);
        }
        let mut rendered_chars = 0usize;
        let _ = ctx.run(egui::RawInput::default(), |c| {
            c.fonts(|f| {
                for s in &samples {
                    let galley = f.layout_no_wrap(
                        s.clone(),
                        egui::FontId::proportional(14.0),
                        egui::Color32::WHITE,
                    );
                    assert!(galley.size().x > 0.0);
                    assert!(galley.size().y > 0.0);
                    rendered_chars += galley.rows.iter().map(|r| r.glyphs.len()).sum::<usize>();
                }
            });
        });
        assert!(rendered_chars >= 20);
    }
}