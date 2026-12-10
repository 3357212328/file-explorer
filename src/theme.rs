//! UI theme: palette, visuals, fonts and the (subsetted) Phosphor icons.
//! Pure presentation — no file IO / threading logic lives here.

use eframe::egui;
use egui::{Color32, CornerRadius, FontFamily, Shadow, Stroke};

pub const ACCENT: Color32 = Color32::from_rgb(47, 111, 235);

// Only these glyphs are embedded (compile-time subset, see egui-phosphor).
egui_phosphor::subset! {
    pub mod icons {
        use regular::{
            ARROW_CLOCKWISE, ARROW_COUNTER_CLOCKWISE, ARROW_LEFT, ARROW_RIGHT, ARROW_UP, BROOM,
            CLIPBOARD, COPY, DESKTOP, DOWNLOAD, EYE, FILE_PLUS, FILE_TEXT, FOLDER_OPEN, FOLDER_PLUS,
            HARD_DRIVE, HOUSE, IMAGE, INFO, LIST, MAGNIFYING_GLASS, MOON, MUSIC_NOTES, PENCIL,
            SCISSORS, SQUARES_FOUR, SUN, TRASH, VIDEO,
        };
    }
}

/// Short alias used all over main.rs: `ic::SCISSORS` etc.
pub use icons::regular as ic;

pub struct Palette {
    pub text: Color32,
    pub dim: Color32,
    pub hover: Color32,
    pub card: Color32,
    pub selected_fill: Color32,
    pub line: Color32,
    /// Layer fills: top toolbar / sidebar / central canvas.
    pub top: Color32,
    pub side: Color32,
    pub center: Color32,
}

pub fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            text: Color32::from_rgb(228, 232, 242),
            dim: Color32::from_rgb(155, 165, 185),
            hover: Color32::from_white_alpha(14),
            card: Color32::from_white_alpha(7),
            selected_fill: ACCENT.linear_multiply(0.35),
            line: Color32::from_white_alpha(18),
            top: Color32::from_rgb(38, 40, 50),
            side: Color32::from_rgb(26, 28, 36),
            center: Color32::from_rgb(32, 34, 43),
        }
    } else {
        Palette {
            text: Color32::from_rgb(28, 32, 42),
            dim: Color32::from_rgb(110, 118, 135),
            hover: Color32::from_black_alpha(12),
            card: Color32::WHITE,
            selected_fill: ACCENT.linear_multiply(0.20),
            line: Color32::from_black_alpha(22),
            top: Color32::WHITE,
            side: Color32::from_rgb(243, 244, 247),
            center: Color32::WHITE,
        }
    }
}

fn lerp_c(a: Color32, b: Color32, t: f32) -> Color32 {
    let ch = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgba_unmultiplied(
        ch(a.r(), b.r()),
        ch(a.g(), b.g()),
        ch(a.b(), b.b()),
        ch(a.a(), b.a()),
    )
}

/// Field-wise palette interpolation for the theme crossfade (250ms).
pub fn lerp_palette(a: &Palette, b: &Palette, t: f32) -> Palette {
    Palette {
        text: lerp_c(a.text, b.text, t),
        dim: lerp_c(a.dim, b.dim, t),
        hover: lerp_c(a.hover, b.hover, t),
        card: lerp_c(a.card, b.card, t),
        selected_fill: lerp_c(a.selected_fill, b.selected_fill, t),
        line: lerp_c(a.line, b.line, t),
        top: lerp_c(a.top, b.top, t),
        side: lerp_c(a.side, b.side, t),
        center: lerp_c(a.center, b.center, t),
    }
}

/// Opaque panel-divider colour (frame strokes from translucent colours came
/// out near-black in screenshots, so blend them by hand here).
pub fn frame_line(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(48, 51, 62)
    } else {
        Color32::from_rgb(219, 222, 229)
    }
}

/// Fonts: Segoe UI first (loaded from the system font file at runtime, so the
/// exe does not grow; a bare font *name* would panic in FontDefinitions
/// because it has no entry in font_data), then the Phosphor subset, then the
/// egui defaults. CJK glyphs missing from both fall through to eframe's
/// system-font provider (Microsoft YaHei on Windows). If Segoe UI is absent
/// the defaults are kept untouched.
pub fn apply_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf") {
        fonts.font_data.insert(
            "Segoe UI".to_owned(),
            std::sync::Arc::new(egui::FontData::from_owned(bytes)),
        );
        if let Some(fam) = fonts.families.get_mut(&FontFamily::Proportional) {
            fam.insert(0, "Segoe UI".to_owned());
        }
    }
    // Named Arial style families for faithful office preview (bold/italic runs).
    // Loaded from system font files at runtime (no exe growth); if a file is
    // missing the family falls back to the proportional chain (Segoe UI etc.).
    let prop_fallback: Vec<String> = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    for (file, name) in [
        (r"C:\Windows\Fonts\arial.ttf", "Arial"),
        (r"C:\Windows\Fonts\arialbd.ttf", "ArialBold"),
        (r"C:\Windows\Fonts\ariali.ttf", "ArialItalic"),
        (r"C:\Windows\Fonts\arialbi.ttf", "ArialBoldItalic"),
    ] {
        let mut fam: Vec<String> = Vec::new();
        if let Ok(bytes) = std::fs::read(file) {
            fonts.font_data.insert(
                name.to_owned(),
                std::sync::Arc::new(egui::FontData::from_owned(bytes)),
            );
            fam.push(name.to_owned());
        }
        fam.extend(prop_fallback.iter().cloned());
        fonts.families.insert(FontFamily::Name(name.into()), fam);
    }
    ic::add_to_fonts(&mut fonts);
    ctx.set_fonts(fonts);
}

/// FontId for an office-preview run: egui has no weight, so bold/italic map to
/// the named Arial families registered in `apply_fonts` (silent fallback to
/// proportional when the Arial files are absent).
pub fn styled_font(bold: bool, italic: bool, size: f32) -> egui::FontId {
    let family = match (bold, italic) {
        (true, true) => FontFamily::Name("ArialBoldItalic".into()),
        (true, false) => FontFamily::Name("ArialBold".into()),
        (false, true) => FontFamily::Name("ArialItalic".into()),
        (false, false) => FontFamily::Name("Arial".into()),
    };
    egui::FontId::new(size, family)
}

fn radii(v: &mut egui::Visuals, widget_r: u8) {
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(widget_r.saturating_sub(1));
    v.widgets.inactive.corner_radius = CornerRadius::same(widget_r);
    v.widgets.hovered.corner_radius = CornerRadius::same(widget_r);
    v.widgets.active.corner_radius = CornerRadius::same(widget_r);
    v.widgets.open.corner_radius = CornerRadius::same(widget_r);
}

/// Apply the Fluent-style visuals for the given mode. Call set_fonts via
/// `apply_fonts` once at startup; this only swaps visuals on theme toggle.
pub fn apply(ctx: &egui::Context, dark: bool) {
    if dark {
        ctx.set_theme(egui::Theme::Dark);
        let mut v = egui::Visuals::dark();
        v.panel_fill = Color32::from_rgb(30, 32, 40);
        v.window_fill = Color32::from_rgb(38, 40, 50);
        v.window_stroke = Stroke::new(1.0, Color32::from_rgb(66, 69, 80));
        v.extreme_bg_color = Color32::from_rgb(23, 24, 29);
        v.text_edit_bg_color = Some(Color32::from_rgb(23, 24, 29));
        v.faint_bg_color = Color32::from_rgb(42, 44, 54);
        v.hyperlink_color = Color32::from_rgb(96, 150, 255);
        v.selection.bg_fill = ACCENT;
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        v.window_shadow = Shadow { offset: [0, 6], blur: 18, spread: 0, color: Color32::from_black_alpha(110) };
        v.popup_shadow = Shadow { offset: [0, 4], blur: 12, spread: 0, color: Color32::from_black_alpha(100) };
        // Toolbar buttons one step above the panel, with a hairline outline.
        v.widgets.inactive.weak_bg_fill = Color32::from_rgb(52, 55, 68);
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_white_alpha(18));
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(63, 67, 83);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_white_alpha(42));
        v.widgets.active.weak_bg_fill = Color32::from_rgb(44, 47, 60);
        v.widgets.open.weak_bg_fill = Color32::from_rgb(52, 55, 68);
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(50, 53, 64));
        radii(&mut v, 7);
        ctx.set_visuals_of(egui::Theme::Dark, v);
    } else {
        ctx.set_theme(egui::Theme::Light);
        let mut v = egui::Visuals::light();
        v.panel_fill = Color32::from_rgb(243, 244, 247);
        v.window_fill = Color32::WHITE;
        v.window_stroke = Stroke::new(1.0, Color32::from_rgb(205, 209, 217));
        v.extreme_bg_color = Color32::WHITE;
        v.text_edit_bg_color = Some(Color32::WHITE);
        v.faint_bg_color = Color32::from_rgb(235, 237, 241);
        v.hyperlink_color = ACCENT;
        v.selection.bg_fill = ACCENT;
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        v.window_shadow = Shadow { offset: [0, 6], blur: 18, spread: 0, color: Color32::from_black_alpha(28) };
        v.popup_shadow = Shadow { offset: [0, 4], blur: 12, spread: 0, color: Color32::from_black_alpha(24) };
        // Fluent buttons: white fill, hairline border, faint hover.
        v.widgets.inactive.weak_bg_fill = Color32::WHITE;
        v.widgets.inactive.bg_fill = Color32::WHITE;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_black_alpha(22));
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(243, 244, 247);
        v.widgets.hovered.bg_fill = Color32::from_rgb(243, 244, 247);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_black_alpha(38));
        v.widgets.active.weak_bg_fill = Color32::from_rgb(235, 237, 241);
        v.widgets.open.weak_bg_fill = Color32::from_rgb(243, 244, 247);
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(212, 215, 222));
        radii(&mut v, 7);
        ctx.set_visuals_of(egui::Theme::Light, v);
    }
}
