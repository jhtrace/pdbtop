//! Colors and text sizes, close to a dark code editor.

use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle};

pub const EDITOR: Color32 = Color32::from_rgb(0x1f, 0x1f, 0x1f);
pub const SIDE: Color32 = Color32::from_rgb(0x18, 0x18, 0x18);
pub const BORDER: Color32 = Color32::from_rgb(0x2b, 0x2b, 0x2b);
pub const HOVER: Color32 = Color32::from_rgb(0x2a, 0x2d, 0x2e);
pub const SELECTED: Color32 = Color32::from_rgb(0x04, 0x39, 0x5e);
pub const ACCENT: Color32 = Color32::from_rgb(0x00, 0x78, 0xd4);
pub const STATUS: Color32 = Color32::from_rgb(0x00, 0x7a, 0xcc);
pub const STATUS_PAUSED: Color32 = Color32::from_rgb(0x6c, 0x3f, 0x9e);
pub const STATUS_ERROR: Color32 = Color32::from_rgb(0xa1, 0x26, 0x0d);

pub const TEXT: Color32 = Color32::from_rgb(0xcc, 0xcc, 0xcc);
pub const TEXT_BRIGHT: Color32 = Color32::from_rgb(0xff, 0xff, 0xff);
pub const TEXT_DIM: Color32 = Color32::from_rgb(0x9d, 0x9d, 0x9d);
pub const TEXT_FAINT: Color32 = Color32::from_rgb(0x6e, 0x76, 0x81);

pub const CPU: Color32 = Color32::from_rgb(0xe5, 0x8e, 0x3a);
pub const MACHINE: Color32 = Color32::from_rgb(0x3b, 0x8e, 0xea);
pub const HEAP: Color32 = Color32::from_rgb(0x4e, 0xc9, 0xb0);
pub const THREAD: Color32 = Color32::from_rgb(0x9c, 0xdc, 0xfe);
pub const WAIT: Color32 = Color32::from_rgb(0xc5, 0x86, 0xc0);
pub const FUNCTION: Color32 = Color32::from_rgb(0xdc, 0xdc, 0xaa);
pub const HOT_LINE: Color32 = Color32::from_rgb(0x4b, 0x35, 0x12);
pub const WARNING: Color32 = Color32::from_rgb(0xcc, 0xa7, 0x00);
pub const GOOD: Color32 = Color32::from_rgb(0x89, 0xd1, 0x85);

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.global_style_mut(|style| {
        style.text_styles = [
            (
                TextStyle::Small,
                FontId::new(11.0, FontFamily::Proportional),
            ),
            (TextStyle::Body, FontId::new(13.0, FontFamily::Proportional)),
            (
                TextStyle::Button,
                FontId::new(13.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Heading,
                FontId::new(15.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Monospace,
                FontId::new(13.0, FontFamily::Monospace),
            ),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(6.0, 4.0);
        style.spacing.button_padding = egui::vec2(10.0, 4.0);
        style.spacing.interact_size.y = 22.0;

        let visuals = &mut style.visuals;
        visuals.panel_fill = EDITOR;
        visuals.window_fill = SIDE;
        visuals.extreme_bg_color = Color32::from_rgb(0x31, 0x31, 0x31);
        visuals.faint_bg_color = SIDE;
        visuals.override_text_color = Some(TEXT);
        visuals.selection.bg_fill = SELECTED;
        visuals.selection.stroke = Stroke::new(1.0, ACCENT);
        visuals.window_stroke = Stroke::new(1.0, BORDER);

        let radius = CornerRadius::same(3);
        let widgets = &mut visuals.widgets;
        widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        widgets.inactive.bg_fill = Color32::from_rgb(0x31, 0x31, 0x31);
        widgets.inactive.weak_bg_fill = Color32::from_rgb(0x31, 0x31, 0x31);
        widgets.inactive.corner_radius = radius;
        widgets.hovered.bg_fill = Color32::from_rgb(0x3c, 0x3c, 0x3c);
        widgets.hovered.weak_bg_fill = Color32::from_rgb(0x3c, 0x3c, 0x3c);
        widgets.hovered.corner_radius = radius;
        widgets.active.corner_radius = radius;
    });
}

/// On Windows, use the fonts the system and code editors use there. The
/// files ship with every Windows install, so nothing is bundled.
#[cfg(windows)]
pub fn load_fonts(ctx: &egui::Context) {
    use eframe::egui::{FontData, FontDefinitions};
    use std::sync::Arc;

    let folder = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
    let read = |name: &str| std::fs::read(format!(r"{folder}\Fonts\{name}")).ok();
    let mut fonts = FontDefinitions::default();
    for (family, file) in [
        (FontFamily::Proportional, "segoeui.ttf"),
        (FontFamily::Monospace, "consola.ttf"),
    ] {
        if let Some(bytes) = read(file) {
            fonts
                .font_data
                .insert(file.to_string(), Arc::new(FontData::from_owned(bytes)));
            if let Some(list) = fonts.families.get_mut(&family) {
                list.insert(0, file.to_string());
            }
        }
    }
    // Segoe UI and Consolas have no Korean, Japanese or Chinese letters.
    // These fonts come with Windows and fill in for them.
    for file in ["malgun.ttf", "YuGothM.ttc", "msyh.ttc"] {
        if let Some(bytes) = read(file) {
            fonts
                .font_data
                .insert(file.to_string(), Arc::new(FontData::from_owned(bytes)));
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                if let Some(list) = fonts.families.get_mut(&family) {
                    list.push(file.to_string());
                }
            }
        }
    }
    ctx.set_fonts(fonts);
}

#[cfg(not(windows))]
pub fn load_fonts(_ctx: &egui::Context) {}
