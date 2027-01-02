//! Canonical semantic color tokens (`00-general-design-contract.md §3`) with Catppuccin Mocha,
//! TC-07 4.5:1 darkened Catppuccin Latte, provisional Aquamarine accent/focus, Primer PR/Issue
//! tokens, and faithful TrueColor / 256 / 16 / `--ascii` degradation (`07.31`, `#649`).

use poimen_config::{ColorDepth, RgbColor, ThemeConfig, ThemePreset};
use ratatui::style::Color;

/// Raw RGB triplet before depth degradation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub const fn to_color(self, depth: ColorDepth, ascii: bool) -> Color {
        if ascii {
            return Color::Reset;
        }
        match depth {
            ColorDepth::TrueColor => Color::Rgb(self.0, self.1, self.2),
            ColorDepth::Ansi256 => Color::Indexed(rgb_to_ansi256(self.0, self.1, self.2)),
            ColorDepth::Ansi16 => rgb_to_ansi16(self.0, self.1, self.2),
            ColorDepth::Auto => Color::Rgb(self.0, self.1, self.2),
        }
    }
}

/// Complete resolved semantic palette for rendering Poimen TUI surfaces (`00 §3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemanticPalette {
    // Chrome & Surfaces
    pub bar_bg: Color,
    pub bar_fg: Color,
    pub bg_canvas: Color,
    pub bg_surface: Color,
    pub bg_elevated: Color,
    pub border_inactive: Color,
    pub border_focus: Color,
    pub selection_bg: Color,
    pub selection_fg: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    pub text_muted: Color,
    pub text_accent: Color,
    pub accent_pty: Color,
    pub accent_nav: Color,
    pub accent_prefix: Color,
    // 8 Canonical Agent States (`00 §3`)
    pub status_working: Color,
    pub status_queued: Color,
    pub status_waiting: Color,
    pub status_done: Color,
    pub status_settled: Color,
    pub status_ongoing: Color,
    pub status_error: Color,
    pub status_stale: Color,
    // Diff Tokens (`00 §3`)
    pub diff_add_bg: Color,
    pub diff_add_fg: Color,
    pub diff_del_bg: Color,
    pub diff_del_fg: Color,
    // Catppuccin Code Syntax Tokens (`00 §3`: Mocha + TC-07 4.5:1 darkened Latte)
    pub syntax_fg: Color,
    pub syntax_muted: Color,
    pub syntax_comment: Color,
    pub syntax_keyword: Color,
    pub syntax_string: Color,
    pub syntax_number: Color,
    pub syntax_function: Color,
    pub syntax_type: Color,
    pub syntax_operator: Color,
    pub syntax_path: Color,
    // GitHub Primer PR & Issue Icon Tokens (`00 §3`, icon color only)
    pub pr_open: Color,
    pub pr_closed: Color,
    pub pr_merged: Color,
    pub pr_draft: Color,
    pub issue_open: Color,
    pub issue_closed: Color,
    pub issue_closed_not_planned: Color,
}

/// Raw RGB token sheet for a theme preset (used both for rendering and WCAG contrast audits).
#[derive(Debug, Clone, Copy)]
pub struct TokenSheet {
    pub bg_canvas: Rgb,
    pub bg_surface: Rgb,
    pub bg_elevated: Rgb,
    pub bg_active: Rgb,
    pub border_hairline: Rgb,
    pub border_focus: Rgb,
    pub text_primary: Rgb,
    pub text_secondary: Rgb,
    pub text_muted: Rgb,
    pub text_accent: Rgb,
    pub accent_pty: Rgb,
    pub accent_nav: Rgb,
    pub accent_prefix: Rgb,
    pub status_working: Rgb,
    pub status_queued: Rgb,
    pub status_waiting: Rgb,
    pub status_done: Rgb,
    pub status_settled: Rgb,
    pub status_ongoing: Rgb,
    pub status_error: Rgb,
    pub status_stale: Rgb,
    pub diff_add_bg: Rgb,
    pub diff_add_fg: Rgb,
    pub diff_del_bg: Rgb,
    pub diff_del_fg: Rgb,
    pub syntax_fg: Rgb,
    pub syntax_muted: Rgb,
    pub syntax_comment: Rgb,
    pub syntax_keyword: Rgb,
    pub syntax_string: Rgb,
    pub syntax_number: Rgb,
    pub syntax_function: Rgb,
    pub syntax_type: Rgb,
    pub syntax_operator: Rgb,
    pub syntax_path: Rgb,
    pub pr_open: Rgb,
    pub pr_closed: Rgb,
    pub pr_merged: Rgb,
    pub pr_draft: Rgb,
}

/// Canonical `00 §3` Poimen Dark + Provisional Aquamarine (`#63DCC6`) + Catppuccin Mocha syntax.
pub const POIMEN_DARK: TokenSheet = TokenSheet {
    bg_canvas: Rgb(0x0D, 0x0F, 0x12),
    bg_surface: Rgb(0x13, 0x16, 0x1B),
    bg_elevated: Rgb(0x1A, 0x1E, 0x25),
    bg_active: Rgb(0x28, 0x2F, 0x3D),
    border_hairline: Rgb(0x24, 0x29, 0x33),
    border_focus: Rgb(0x63, 0xDC, 0xC6), // aquamarine-300
    text_primary: Rgb(0xE8, 0xED, 0xF5),
    text_secondary: Rgb(0xB7, 0xC0, 0xCE),
    text_muted: Rgb(0x90, 0x9B, 0xAD),
    text_accent: Rgb(0x63, 0xDC, 0xC6),   // aquamarine-300
    accent_pty: Rgb(0x14, 0x69, 0x47),    // emerald dark pill bg (high contrast with white fg)
    accent_nav: Rgb(0x08, 0x68, 0x5C),    // aquamarine-800 pill bg (high contrast with white fg)
    accent_prefix: Rgb(0xF2, 0xC4, 0x6D), // status-waiting amber (high contrast with black fg)
    status_working: Rgb(0x76, 0xC7, 0xFF),
    status_queued: Rgb(0x80, 0xBB, 0xD0),
    status_waiting: Rgb(0xF2, 0xC4, 0x6D),
    status_done: Rgb(0x70, 0xD8, 0xAC),
    status_settled: Rgb(0xA7, 0xB0, 0xBF),
    status_ongoing: Rgb(0xB7, 0xC0, 0xCE),
    status_error: Rgb(0xFF, 0x93, 0x99),
    status_stale: Rgb(0xC8, 0xA8, 0xEE),
    diff_add_bg: Rgb(0x14, 0x2F, 0x25),
    diff_add_fg: Rgb(0x7D, 0xE0, 0xAC),
    diff_del_bg: Rgb(0x38, 0x1F, 0x26),
    diff_del_fg: Rgb(0xFF, 0xA2, 0xAF),
    // Catppuccin Mocha upstream syntax (`00 §3`)
    syntax_fg: Rgb(0xCD, 0xD6, 0xF4),
    syntax_muted: Rgb(0xA6, 0xAD, 0xC8),
    syntax_comment: Rgb(0x93, 0x99, 0xB2),
    syntax_keyword: Rgb(0xCB, 0xA6, 0xF7),
    syntax_string: Rgb(0xA6, 0xE3, 0xA1),
    syntax_number: Rgb(0xFA, 0xB3, 0x87),
    syntax_function: Rgb(0x89, 0xB4, 0xFA),
    syntax_type: Rgb(0xF9, 0xE2, 0xAF),
    syntax_operator: Rgb(0x89, 0xDC, 0xEB),
    syntax_path: Rgb(0xB4, 0xBE, 0xFE),
    // GitHub Primer Dark (`00 §3`)
    pr_open: Rgb(0x3F, 0xB9, 0x50),
    pr_closed: Rgb(0xF8, 0x51, 0x49),
    pr_merged: Rgb(0xAB, 0x7D, 0xF8),
    pr_draft: Rgb(0x91, 0x98, 0xA1),
};

/// Canonical `00 §3` Poimen Light + Aquamarine (`#08685C`) + TC-07 4.5:1 darkened Latte syntax.
pub const POIMEN_LIGHT: TokenSheet = TokenSheet {
    bg_canvas: Rgb(0xF3, 0xF5, 0xF8),
    bg_surface: Rgb(0xFF, 0xFF, 0xFF),
    bg_elevated: Rgb(0xF8, 0xFA, 0xFC),
    bg_active: Rgb(0xE2, 0xE8, 0xF0),
    border_hairline: Rgb(0xD3, 0xD9, 0xE2),
    border_focus: Rgb(0x08, 0x68, 0x5C), // aquamarine-800
    text_primary: Rgb(0x18, 0x21, 0x2F),
    text_secondary: Rgb(0x46, 0x53, 0x66),
    text_muted: Rgb(0x5E, 0x68, 0x77),
    text_accent: Rgb(0x08, 0x68, 0x5C), // aquamarine-800
    accent_pty: Rgb(0x14, 0x69, 0x47),
    accent_nav: Rgb(0x08, 0x68, 0x5C),
    accent_prefix: Rgb(0xD9, 0x98, 0x1E),
    status_working: Rgb(0x07, 0x5E, 0x96),
    status_queued: Rgb(0x24, 0x64, 0x78),
    status_waiting: Rgb(0x82, 0x57, 0x00),
    status_done: Rgb(0x14, 0x69, 0x47),
    status_settled: Rgb(0x59, 0x65, 0x75),
    status_ongoing: Rgb(0x53, 0x61, 0x76),
    status_error: Rgb(0xA9, 0x2C, 0x38),
    status_stale: Rgb(0x72, 0x50, 0x94),
    diff_add_bg: Rgb(0xE9, 0xF7, 0xEF),
    diff_add_fg: Rgb(0x16, 0x63, 0x3A),
    diff_del_bg: Rgb(0xFF, 0xF0, 0xF2),
    diff_del_fg: Rgb(0xA4, 0x2C, 0x43),
    // TC-07 4.5:1 darkened Catppuccin Latte syntax (`00 §3`)
    syntax_fg: Rgb(0x38, 0x3B, 0x54),
    syntax_muted: Rgb(0x53, 0x57, 0x70),
    syntax_comment: Rgb(0x5C, 0x60, 0x74),
    syntax_keyword: Rgb(0x72, 0x2B, 0xBA),
    syntax_string: Rgb(0x26, 0x6D, 0x1C),
    syntax_number: Rgb(0xB3, 0x42, 0x00), // explicitly darkened from #FE640B per 00 §3
    syntax_function: Rgb(0x1B, 0x55, 0xB8),
    syntax_type: Rgb(0x82, 0x57, 0x00),
    syntax_operator: Rgb(0x04, 0x68, 0x82),
    syntax_path: Rgb(0x46, 0x52, 0xBA),
    // GitHub Primer Light (`00 §3`)
    pr_open: Rgb(0x1A, 0x7F, 0x37),
    pr_closed: Rgb(0xD1, 0x24, 0x2F),
    pr_merged: Rgb(0x82, 0x50, 0xDF),
    pr_draft: Rgb(0x59, 0x63, 0x6E),
};

/// Catppuccin Mocha surfaces paired with Poimen Aquamarine focus & Mocha syntax (`00 §3`).
pub const CATPPUCCIN_MOCHA: TokenSheet = TokenSheet {
    bg_canvas: Rgb(0x11, 0x11, 0x1B),   // crust
    bg_surface: Rgb(0x1E, 0x1E, 0x2E),  // base
    bg_elevated: Rgb(0x18, 0x18, 0x25), // mantle
    bg_active: Rgb(0x31, 0x32, 0x44),   // surface0
    border_hairline: Rgb(0x45, 0x47, 0x5A),
    border_focus: Rgb(0x63, 0xDC, 0xC6), // aquamarine-300
    text_primary: Rgb(0xCD, 0xD6, 0xF4),
    text_secondary: Rgb(0xBA, 0xC2, 0xDE),
    text_muted: Rgb(0xA6, 0xAD, 0xC8),
    text_accent: Rgb(0x63, 0xDC, 0xC6),
    accent_pty: Rgb(0x1F, 0x6E, 0x4C),
    accent_nav: Rgb(0x08, 0x68, 0x5C),
    accent_prefix: Rgb(0xF9, 0xE2, 0xAF),
    status_working: Rgb(0x89, 0xB4, 0xFA),
    status_queued: Rgb(0x74, 0xC7, 0xEC),
    status_waiting: Rgb(0xF9, 0xE2, 0xAF),
    status_done: Rgb(0xA6, 0xE3, 0xA1),
    status_settled: Rgb(0xA6, 0xAD, 0xC8),
    status_ongoing: Rgb(0xBA, 0xC2, 0xDE),
    status_error: Rgb(0xF3, 0x8B, 0xA8),
    status_stale: Rgb(0xCB, 0xA6, 0xF7),
    ..POIMEN_DARK
};

/// Darkened 4.5:1 Catppuccin Latte surfaces paired with Poimen Aquamarine focus (`00 §3`).
pub const CATPPUCCIN_LATTE: TokenSheet = TokenSheet {
    bg_canvas: Rgb(0xE6, 0xE9, 0xEF),  // mantle
    bg_surface: Rgb(0xEF, 0xF1, 0xF5), // base
    bg_elevated: Rgb(0xF8, 0xFA, 0xFC),
    bg_active: Rgb(0xCC, 0xD0, 0xDA), // surface0
    border_hairline: Rgb(0xBC, 0xC0, 0xCC),
    border_focus: Rgb(0x08, 0x68, 0x5C), // aquamarine-800
    text_primary: Rgb(0x38, 0x3B, 0x54),
    text_secondary: Rgb(0x4C, 0x4F, 0x69),
    text_muted: Rgb(0x55, 0x59, 0x70),
    text_accent: Rgb(0x08, 0x68, 0x5C),
    accent_pty: Rgb(0x14, 0x69, 0x47),
    accent_nav: Rgb(0x08, 0x68, 0x5C),
    accent_prefix: Rgb(0xD9, 0x98, 0x1E),
    ..POIMEN_LIGHT
};

/// Detect effective color depth when `ColorDepth::Auto` is configured (`07.31`).
pub fn effective_depth(depth: ColorDepth) -> ColorDepth {
    if depth != ColorDepth::Auto {
        return depth;
    }
    if std::env::var_os("NO_COLOR").is_some() {
        return ColorDepth::Ansi16;
    }
    if let Ok(ct) = std::env::var("COLORTERM") {
        let low = ct.to_ascii_lowercase();
        if low.contains("truecolor") || low.contains("24bit") {
            return ColorDepth::TrueColor;
        }
    }
    if let Ok(term) = std::env::var("TERM") {
        let low = term.to_ascii_lowercase();
        if low == "dumb" || low == "linux" || low == "vt100" {
            return ColorDepth::Ansi16;
        }
        if low.contains("256color") {
            return ColorDepth::Ansi256;
        }
    }
    ColorDepth::TrueColor
}

/// Resolve a `ThemeConfig` into concrete ratatui `Color`s respecting `color_depth` and `--ascii`.
pub fn resolve(theme: &ThemeConfig, ascii: bool) -> SemanticPalette {
    let depth = effective_depth(theme.color_depth);
    if theme.preset == ThemePreset::Ansi {
        return ansi_palette(theme, ascii);
    }
    let sheet = match theme.preset {
        ThemePreset::Dark => &POIMEN_DARK,
        ThemePreset::Light => &POIMEN_LIGHT,
        ThemePreset::CatppuccinMocha => &CATPPUCCIN_MOCHA,
        ThemePreset::CatppuccinLatte => &CATPPUCCIN_LATTE,
        ThemePreset::Ansi => return ansi_palette(theme, ascii),
    };
    let c = |rgb: Rgb| rgb.to_color(depth, ascii);
    let ov = |opt: Option<RgbColor>, fallback: Rgb| {
        opt.map(|x| Rgb(x.r, x.g, x.b))
            .unwrap_or(fallback)
            .to_color(depth, ascii)
    };
    SemanticPalette {
        bar_bg: ov(theme.bar_bg, sheet.bg_elevated),
        bar_fg: ov(theme.bar_fg, sheet.text_primary),
        bg_canvas: c(sheet.bg_canvas),
        bg_surface: c(sheet.bg_surface),
        bg_elevated: c(sheet.bg_elevated),
        border_inactive: ov(theme.border_inactive, sheet.border_hairline),
        border_focus: c(sheet.border_focus),
        selection_bg: ov(theme.selection_bg, sheet.bg_active),
        selection_fg: ov(theme.selection_fg, sheet.text_primary),
        text_primary: c(sheet.text_primary),
        text_secondary: c(sheet.text_secondary),
        text_muted: c(sheet.text_muted),
        text_accent: c(sheet.text_accent),
        accent_pty: ov(theme.accent_pty, sheet.accent_pty),
        accent_nav: ov(theme.accent_nav, sheet.accent_nav),
        accent_prefix: ov(theme.accent_prefix, sheet.accent_prefix),
        status_working: c(sheet.status_working),
        status_queued: c(sheet.status_queued),
        status_waiting: c(sheet.status_waiting),
        status_done: c(sheet.status_done),
        status_settled: c(sheet.status_settled),
        status_ongoing: c(sheet.status_ongoing),
        status_error: c(sheet.status_error),
        status_stale: c(sheet.status_stale),
        diff_add_bg: c(sheet.diff_add_bg),
        diff_add_fg: c(sheet.diff_add_fg),
        diff_del_bg: c(sheet.diff_del_bg),
        diff_del_fg: c(sheet.diff_del_fg),
        syntax_fg: c(sheet.syntax_fg),
        syntax_muted: c(sheet.syntax_muted),
        syntax_comment: c(sheet.syntax_comment),
        syntax_keyword: c(sheet.syntax_keyword),
        syntax_string: c(sheet.syntax_string),
        syntax_number: c(sheet.syntax_number),
        syntax_function: c(sheet.syntax_function),
        syntax_type: c(sheet.syntax_type),
        syntax_operator: c(sheet.syntax_operator),
        syntax_path: c(sheet.syntax_path),
        pr_open: c(sheet.pr_open),
        pr_closed: c(sheet.pr_closed),
        pr_merged: c(sheet.pr_merged),
        pr_draft: c(sheet.pr_draft),
        issue_open: c(sheet.pr_open),
        issue_closed: c(sheet.pr_merged),
        issue_closed_not_planned: c(sheet.pr_draft),
    }
}

fn ansi_palette(theme: &ThemeConfig, ascii: bool) -> SemanticPalette {
    let depth = if ascii {
        ColorDepth::Ansi16
    } else {
        effective_depth(theme.color_depth)
    };
    let ov = |opt: Option<RgbColor>, fallback: Color| {
        if ascii {
            Color::Reset
        } else {
            opt.map(|x| Rgb(x.r, x.g, x.b).to_color(depth, false))
                .unwrap_or(fallback)
        }
    };
    let p = |c: Color| if ascii { Color::Reset } else { c };
    SemanticPalette {
        bar_bg: ov(theme.bar_bg, Color::Black),
        bar_fg: ov(theme.bar_fg, Color::White),
        bg_canvas: p(Color::Black),
        bg_surface: p(Color::Reset),
        bg_elevated: p(Color::Black),
        border_inactive: ov(theme.border_inactive, Color::DarkGray),
        border_focus: p(Color::Cyan),
        selection_bg: ov(theme.selection_bg, Color::DarkGray),
        selection_fg: ov(theme.selection_fg, Color::White),
        text_primary: p(Color::White),
        text_secondary: p(Color::Gray),
        text_muted: p(Color::DarkGray),
        text_accent: p(Color::Cyan),
        accent_pty: ov(theme.accent_pty, Color::Green),
        accent_nav: ov(theme.accent_nav, Color::Cyan),
        accent_prefix: ov(theme.accent_prefix, Color::Yellow),
        status_working: p(Color::LightCyan),
        status_queued: p(Color::Cyan),
        status_waiting: p(Color::Yellow),
        status_done: p(Color::Green),
        status_settled: p(Color::DarkGray),
        status_ongoing: p(Color::Gray),
        status_error: p(Color::Red),
        status_stale: p(Color::Magenta),
        diff_add_bg: p(Color::Reset),
        diff_add_fg: p(Color::Green),
        diff_del_bg: p(Color::Reset),
        diff_del_fg: p(Color::Red),
        syntax_fg: p(Color::White),
        syntax_muted: p(Color::Gray),
        syntax_comment: p(Color::DarkGray),
        syntax_keyword: p(Color::Magenta),
        syntax_string: p(Color::Green),
        syntax_number: p(Color::Yellow),
        syntax_function: p(Color::Blue),
        syntax_type: p(Color::LightYellow),
        syntax_operator: p(Color::Cyan),
        syntax_path: p(Color::LightBlue),
        pr_open: p(Color::Green),
        pr_closed: p(Color::Red),
        pr_merged: p(Color::Magenta),
        pr_draft: p(Color::DarkGray),
        issue_open: p(Color::Green),
        issue_closed: p(Color::Magenta),
        issue_closed_not_planned: p(Color::DarkGray),
    }
}

/// Convert 24-bit RGB to nearest xterm 256-color index (6×6×6 color cube + 24-step grayscale).
pub const fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    // Check grayscale ramp (232..=255) when chroma is low.
    let max_c = if r >= g && r >= b {
        r
    } else if g >= b {
        g
    } else {
        b
    };
    let min_c = if r <= g && r <= b {
        r
    } else if g <= b {
        g
    } else {
        b
    };
    if max_c - min_c < 10 {
        if r < 8 {
            return 16;
        }
        if r > 248 {
            return 231;
        }
        return 232 + (((r as u16 - 8) * 24) / 247) as u8;
    }
    let ri = ((r as u16 * 5 + 127) / 255) as u8;
    let gi = ((g as u16 * 5 + 127) / 255) as u8;
    let bi = ((b as u16 * 5 + 127) / 255) as u8;
    16 + 36 * ri + 6 * gi + bi
}

/// Convert 24-bit RGB to nearest standard 16-color ANSI palette entry.
pub const fn rgb_to_ansi16(r: u8, g: u8, b: u8) -> Color {
    const TABLE: [(u8, u8, u8, Color); 16] = [
        (0, 0, 0, Color::Black),
        (170, 0, 0, Color::Red),
        (0, 170, 0, Color::Green),
        (170, 120, 0, Color::Yellow),
        (0, 0, 170, Color::Blue),
        (170, 0, 170, Color::Magenta),
        (0, 170, 170, Color::Cyan),
        (185, 185, 185, Color::Gray),
        (90, 90, 90, Color::DarkGray),
        (255, 85, 85, Color::LightRed),
        (85, 255, 85, Color::LightGreen),
        (255, 255, 85, Color::LightYellow),
        (85, 85, 255, Color::LightBlue),
        (255, 85, 255, Color::LightMagenta),
        (85, 255, 255, Color::LightCyan),
        (255, 255, 255, Color::White),
    ];
    let mut best = Color::White;
    let mut best_dist = u32::MAX;
    let mut i = 0;
    while i < TABLE.len() {
        let (tr, tg, tb, col) = TABLE[i];
        let dr = r as i32 - tr as i32;
        let dg = g as i32 - tg as i32;
        let db = b as i32 - tb as i32;
        let d = (dr * dr + dg * dg + db * db) as u32;
        if d < best_dist {
            best_dist = d;
            best = col;
        }
        i += 1;
    }
    best
}

/// WCAG 2.1 relative luminance in `[0.0, 1.0]`.
pub fn relative_luminance(rgb: Rgb) -> f64 {
    let lin = |ch: u8| {
        let s = ch as f64 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(rgb.0) + 0.7152 * lin(rgb.1) + 0.0722 * lin(rgb.2)
}

/// WCAG 2.1 contrast ratio (`1.0` to `21.0`).
pub fn contrast_ratio(fg: Rgb, bg: Rgb) -> f64 {
    let l1 = relative_luminance(fg);
    let l2 = relative_luminance(bg);
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_four_rgb_themes_meet_wcag_4_5_to_1_for_text_status_and_syntax_tokens() {
        let sheets = [
            ("Poimen Dark", &POIMEN_DARK),
            ("Poimen Light", &POIMEN_LIGHT),
            ("Catppuccin Mocha", &CATPPUCCIN_MOCHA),
            ("Catppuccin Latte (4.5:1)", &CATPPUCCIN_LATTE),
        ];
        for (name, s) in sheets {
            let fg_tokens = [
                ("text_primary", s.text_primary),
                ("text_secondary", s.text_secondary),
                ("text_muted", s.text_muted),
                ("text_accent", s.text_accent),
                ("status_working", s.status_working),
                ("status_queued", s.status_queued),
                ("status_waiting", s.status_waiting),
                ("status_done", s.status_done),
                ("status_settled", s.status_settled),
                ("status_ongoing", s.status_ongoing),
                ("status_error", s.status_error),
                ("status_stale", s.status_stale),
                ("syntax_fg", s.syntax_fg),
                ("syntax_keyword", s.syntax_keyword),
                ("syntax_string", s.syntax_string),
                ("syntax_number", s.syntax_number),
                ("syntax_function", s.syntax_function),
                ("syntax_type", s.syntax_type),
                ("syntax_operator", s.syntax_operator),
                ("syntax_path", s.syntax_path),
            ];
            for (tok, fg) in fg_tokens {
                let ratio = contrast_ratio(fg, s.bg_surface);
                assert!(
                    ratio >= 4.5,
                    "{name} token `{tok}` contrast {ratio:.2}:1 < 4.5:1 on bg_surface"
                );
            }
            // Diff foreground on matching diff background >= 4.5:1 (`00 §3`).
            assert!(
                contrast_ratio(s.diff_add_fg, s.diff_add_bg) >= 4.5,
                "{name} diff_add"
            );
            assert!(
                contrast_ratio(s.diff_del_fg, s.diff_del_bg) >= 4.5,
                "{name} diff_del"
            );
            // Primer PR/Issue icon tokens >= 3.0:1 non-text target (`00 §3`).
            for (tok, ic) in [
                ("pr_open", s.pr_open),
                ("pr_closed", s.pr_closed),
                ("pr_merged", s.pr_merged),
                ("pr_draft", s.pr_draft),
            ] {
                let ratio = contrast_ratio(ic, s.bg_surface);
                assert!(
                    ratio >= 3.0,
                    "{name} Primer `{tok}` contrast {ratio:.2}:1 < 3.0:1"
                );
            }
        }
    }

    #[test]
    fn color_depth_degrades_cleanly_to_256_16_and_ascii() {
        let mut cfg = ThemeConfig {
            preset: ThemePreset::CatppuccinMocha,
            color_depth: ColorDepth::TrueColor,
            ..Default::default()
        };
        let p_tc = resolve(&cfg, false);
        assert!(matches!(p_tc.text_accent, Color::Rgb(0x63, 0xDC, 0xC6)));

        cfg.color_depth = ColorDepth::Ansi256;
        let p_256 = resolve(&cfg, false);
        assert!(matches!(p_256.text_accent, Color::Indexed(_)));

        cfg.color_depth = ColorDepth::Ansi16;
        let p_16 = resolve(&cfg, false);
        assert!(!matches!(
            p_16.text_accent,
            Color::Rgb(_, _, _) | Color::Indexed(_)
        ));

        let p_ascii = resolve(&cfg, true);
        assert_eq!(p_ascii.text_accent, Color::Reset);
        assert_eq!(p_ascii.bar_bg, Color::Reset);
    }
}
