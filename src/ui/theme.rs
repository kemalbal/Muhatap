//! Colours, fonts and small widget helpers shared by every screen. The look follows the Python prototype: a calm dark
//! slate background, light text, one amber accent.

use std::sync::Arc;

use eframe::egui;
use eframe::egui::{
    Button, Color32, CornerRadius, CursorIcon, FontData, FontDefinitions, FontFamily, FontId, Response, RichText,
    Sense, Stroke, StrokeKind, TextStyle, Ui, Vec2, WidgetInfo, WidgetType,
};

/// All colours used by the interface. Keeping them together makes a future light or high-contrast palette a
/// single change instead of a search through every screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub background: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    /// Something is under way or needs a look (searching, downloading, outdated); the same amber family as the accent.
    pub warning: Color32,
    pub success: Color32,
    pub danger: Color32,
    pub panel: Color32,
    pub panel_hover: Color32,
    pub history_card: Color32,
    pub history_outline: Color32,
    pub line: Color32,
    pub progress: Color32,
    pub on_accent: Color32,
    pub activity: Color32,
    pub qr_light: Color32,
    pub qr_dark: Color32,
    /// Background of selected text.
    pub selection: Color32,
}

pub const DARK: Palette = Palette {
    background: Color32::from_rgb(0x1f, 0x24, 0x30),
    text: Color32::from_rgb(0xe8, 0xe6, 0xe3),
    muted: Color32::from_rgb(0x9a, 0xa0, 0xaa),
    accent: Color32::from_rgb(0xf2, 0xb8, 0x4b),
    warning: Color32::from_rgb(0xe8, 0xa8, 0x3a),
    success: Color32::from_rgb(0x7c, 0xcf, 0x8a),
    danger: Color32::from_rgb(0xf0, 0x7a, 0x6a),
    panel: Color32::from_rgb(0x2a, 0x30, 0x3d),
    panel_hover: Color32::from_rgb(0x34, 0x3b, 0x4b),
    history_card: Color32::from_rgb(0x38, 0x49, 0x5b),
    history_outline: Color32::from_rgb(0x89, 0x9d, 0xaf),
    line: Color32::from_rgb(0x35, 0x3b, 0x48),
    progress: Color32::from_rgb(0x96, 0x6f, 0x26),
    on_accent: Color32::from_rgb(0x1f, 0x24, 0x30),
    activity: Color32::from_rgb(0xc9, 0xc7, 0xc4),
    qr_light: Color32::WHITE,
    qr_dark: Color32::BLACK,
    selection: Color32::from_rgba_premultiplied(0x55, 0x41, 0x1a, 90),
};

// Compatibility names keep call sites concise while every value still comes from the palette above.
pub const BG: Color32 = DARK.background;
pub const TEXT: Color32 = DARK.text;
pub const MUTED: Color32 = DARK.muted;
pub const ACCENT: Color32 = DARK.accent;
pub const WARN: Color32 = DARK.warning;
pub const GREEN: Color32 = DARK.success;
pub const RED: Color32 = DARK.danger;
pub const BOX: Color32 = DARK.panel;
pub const BOX_HOVER: Color32 = DARK.panel_hover;
pub const LINE: Color32 = DARK.line;
pub const PROGRESS: Color32 = DARK.progress;
pub const ON_ACCENT: Color32 = DARK.on_accent;
pub const ACTIVITY: Color32 = DARK.activity;
pub const QR_LIGHT: Color32 = DARK.qr_light;
pub const QR_DARK: Color32 = DARK.qr_dark;

/// Name of the bold font family registered by [`install_fonts`].
pub const BOLD: &str = "bold";

/// The app icon (`assets/icon/muhatap-256.png`) for the window.
///
/// On Windows, when the executable carries the icon resource, the icon is empty instead: the window takes the
/// resource (`super::winicon`), which has a hand-tuned image per size, and an empty icon keeps eframe from scaling the
/// PNG over it.
pub fn app_icon() -> egui::IconData {
    #[cfg(windows)]
    if super::winicon::has_resource_icon() {
        return egui::IconData::default();
    }
    eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon/muhatap-256.png")).unwrap_or_default()
}

/// Rounding used by buttons, boxes and chips.
pub fn radius() -> CornerRadius {
    CornerRadius::same(4)
}

/// Loads Segoe UI (regular and semibold) when present so Turkish text looks native; otherwise the bundled fonts,
/// which also cover ğ ş ı İ ç ö ü, stay in charge. A "bold" family always exists.
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let load = |file: &str| std::fs::read(std::path::Path::new(r"C:\Windows\Fonts").join(file)).ok();
    let regular = load("segoeui.ttf");
    let semibold = load("seguisb.ttf");

    if let Some(bytes) = regular {
        fonts.font_data.insert("segoe".into(), Arc::new(FontData::from_owned(bytes)));
        fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "segoe".into());
    }
    let mut bold_stack = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    if let Some(bytes) = semibold {
        fonts.font_data.insert("segoe-semibold".into(), Arc::new(FontData::from_owned(bytes)));
        bold_stack.insert(0, "segoe-semibold".into());
    }
    fonts.families.insert(FontFamily::Name(BOLD.into()), bold_stack);
    ctx.set_fonts(fonts);
}

/// Applies the dark theme and text sizes.
pub fn apply(ctx: &egui::Context) {
    // The OS may be in light mode; Muhatap is always dark.
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(configure_style);
}

fn configure_style(style: &mut egui::Style) {
    let v = &mut style.visuals;
    *v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = BG;
    v.extreme_bg_color = BOX;
    v.faint_bg_color = BOX;
    v.override_text_color = Some(TEXT);
    v.hyperlink_color = ACCENT;
    v.selection.bg_fill = DARK.selection;
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    v.window_stroke = Stroke::new(1.0_f32, LINE);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
    for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
        w.corner_radius = radius();
    }
    v.widgets.inactive.weak_bg_fill = BOX;
    v.widgets.inactive.bg_fill = BOX;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, LINE);
    v.widgets.hovered.weak_bg_fill = BOX_HOVER;
    v.widgets.hovered.bg_fill = BOX_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, MUTED);
    v.widgets.active.weak_bg_fill = BOX_HOVER;
    v.widgets.active.bg_fill = BOX_HOVER;

    // An 8-point grid: 8 between items, 32-point controls, 16 inside panels.
    style.spacing.item_spacing = Vec2::splat(8.0);
    style.spacing.button_padding = Vec2::new(16.0, 6.0);
    style.spacing.interact_size.y = 32.0;
    style.spacing.scroll.bar_width = 8.0;
    let prop = FontFamily::Proportional;
    style.text_styles.insert(TextStyle::Body, FontId::new(14.5, prop.clone()));
    style.text_styles.insert(TextStyle::Button, FontId::new(14.0, prop.clone()));
    style.text_styles.insert(TextStyle::Small, FontId::new(12.5, prop.clone()));
    style.text_styles.insert(TextStyle::Heading, FontId::new(22.0, FontFamily::Name(BOLD.into())));
}

/// Bold text in the semibold family.
pub fn bold(text: impl Into<String>) -> RichText {
    RichText::new(text).family(FontFamily::Name(BOLD.into()))
}

/// Muted secondary text.
pub fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text).color(MUTED)
}

/// Small muted text, used for hints and field labels.
pub fn hint(text: impl Into<String>) -> RichText {
    RichText::new(text).color(MUTED).size(13.0)
}

/// Accent-coloured section title.
pub fn section(text: impl Into<String>) -> RichText {
    bold(text).color(ACCENT).size(15.5)
}

/// The main call-to-action: amber with dark text.
pub fn primary_button(ui: &mut Ui, text: &str) -> Response {
    ui.add(Button::new(bold(text).color(ON_ACCENT)).fill(ACCENT).stroke(Stroke::NONE).corner_radius(radius()))
}

/// A secondary button.
pub fn button(ui: &mut Ui, text: &str) -> Response {
    ui.add(Button::new(text))
}

/// A toggle chip: amber when selected.
pub fn chip(ui: &mut Ui, text: &str, selected: bool) -> Response {
    let b = if selected {
        Button::new(bold(text).color(ON_ACCENT)).fill(ACCENT).stroke(Stroke::NONE)
    } else {
        Button::new(text)
    };
    ui.add(b.corner_radius(radius()))
}

/// Draws a titled panel (the grey box used by wizard steps and settings sections).
pub fn panel<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .fill(BOX)
        .stroke(Stroke::new(1.0_f32, LINE))
        .corner_radius(radius())
        .inner_margin(egui::Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// A small coloured status dot followed by text.
pub fn status_dot(ui: &mut Ui, color: Color32, text: impl Into<String>) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), 4.5, color);
        ui.label(text.into());
    });
}

/// A compact clickable state shown in the main header ("Telefon bağlı"). Drawn as one widget so the whole pill takes
/// the click, and announced as a button with its text for screen readers and UI tests.
pub fn status_pill(ui: &mut Ui, color: Color32, text: &str) -> Response {
    let galley = ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(13.0), TEXT);
    let (pad, dot) = (Vec2::new(12.0, 4.0), 8.0);
    let size = Vec2::new(pad.x * 2.0 + dot + 8.0 + galley.size().x, (galley.size().y + pad.y * 2.0).max(24.0));
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), text));
    if ui.is_rect_visible(rect) {
        let fill = if response.hovered() { BOX_HOVER } else { BOX };
        let painter = ui.painter();
        painter.rect(rect, CornerRadius::same(12), fill, Stroke::new(1.0_f32, color), StrokeKind::Inside);
        painter.circle_filled(egui::pos2(rect.left() + pad.x + dot / 2.0, rect.center().y), dot / 2.0, color);
        let at = egui::pos2(rect.left() + pad.x + dot + 8.0, rect.center().y - galley.size().y / 2.0);
        painter.galley(at, galley, TEXT);
    }
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// A small round marker drawn after a tab label when that tab needs attention (setup waiting, phone problem).
pub fn attention_dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

/// A round step number; a green check mark once the step is done.
pub fn step_badge(ui: &mut Ui, n: usize, done: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(26.0), egui::Sense::hover());
    let painter = ui.painter();
    let c = rect.center();
    if done {
        painter.circle_filled(c, 12.0, GREEN);
        let stroke = Stroke::new(2.2_f32, ON_ACCENT);
        let (a, b, d) = (c + Vec2::new(-5.0, 0.5), c + Vec2::new(-1.5, 4.0), c + Vec2::new(5.5, -3.5));
        painter.line_segment([a, b], stroke);
        painter.line_segment([b, d], stroke);
    } else {
        painter.circle(c, 12.0, BOX_HOVER, Stroke::new(1.5_f32, ACCENT));
        painter.text(
            c,
            egui::Align2::CENTER_CENTER,
            n.to_string(),
            FontId::new(14.0, FontFamily::Name(BOLD.into())),
            ACCENT,
        );
    }
}
