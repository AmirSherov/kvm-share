//! Цвета, шрифты и общие элементы окна.

use eframe::egui::{self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Response, RichText, Stroke, Ui, Vec2, vec2};

pub const BG: Color32 = Color32::from_rgb(0x0A, 0x0E, 0x16);
pub const PANEL: Color32 = Color32::from_rgb(0x12, 0x18, 0x25);
pub const PANEL2: Color32 = Color32::from_rgb(0x1A, 0x22, 0x34);
pub const LINE: Color32 = Color32::from_rgb(0x2A, 0x35, 0x50);
pub const TEXT: Color32 = Color32::from_rgb(0xE9, 0xEE, 0xF7);
pub const MUTED: Color32 = Color32::from_rgb(0x9A, 0xA7, 0xBD);
pub const AMBER: Color32 = Color32::from_rgb(0xFF, 0xB2, 0x24);
pub const TEAL: Color32 = Color32::from_rgb(0x2D, 0xE0, 0xC0);
pub const RED: Color32 = Color32::from_rgb(0xFF, 0x7A, 0x70);
const INK: Color32 = Color32::from_rgb(0x17, 0x11, 0x04);

pub fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("bold".into()))
}

pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let dir = std::env::var_os("WINDIR").map_or_else(|| "C:\\Windows".into(), std::path::PathBuf::from).join("Fonts");
    let mut bold = fonts.families[&FontFamily::Proportional].clone();
    // Системный шрифт Windows; если его нет, остаются встроенные.
    for (name, file) in [("segoe", "segoeui.ttf"), ("segoe-bold", "seguisb.ttf")] {
        if let Ok(bytes) = std::fs::read(dir.join(file)) {
            fonts.font_data.insert(name.into(), FontData::from_owned(bytes).into());
            if name == "segoe" {
                fonts.families.get_mut(&FontFamily::Proportional).expect("семейство есть всегда").insert(0, name.into());
            } else {
                bold.insert(0, name.into());
            }
        }
    }
    fonts.families.insert(FontFamily::Name("bold".into()), bold);
    ctx.set_fonts(fonts);
    ctx.set_theme(egui::Theme::Dark);

    ctx.style_mut_of(egui::Theme::Dark, |s| {
        use egui::TextStyle::*;
        s.text_styles = [
            (Small, FontId::proportional(12.5)),
            (Body, FontId::proportional(15.0)),
            (Button, FontId::proportional(15.0)),
            (Heading, self::bold(21.0)),
            (Monospace, FontId::monospace(14.0)),
        ]
        .into();
        s.spacing.item_spacing = vec2(10.0, 8.0);
        s.spacing.button_padding = vec2(14.0, 7.0);
        s.spacing.interact_size.y = 30.0;
        s.spacing.slider_width = 190.0;
        s.spacing.icon_width = 20.0;
        s.spacing.icon_width_inner = 12.0;
        s.spacing.icon_spacing = 8.0;
        let v = &mut s.visuals;
        v.panel_fill = BG;
        v.window_fill = PANEL;
        v.extreme_bg_color = Color32::from_rgb(0x07, 0x0A, 0x10);
        v.override_text_color = Some(TEXT);
        v.selection.bg_fill = AMBER.gamma_multiply(0.35);
        v.selection.stroke = Stroke::new(1.0, AMBER);
        v.slider_trailing_fill = true;
        for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open, &mut v.widgets.noninteractive] {
            w.corner_radius = CornerRadius::same(8);
            w.expansion = 0.0;
        }
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
        for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active] {
            w.fg_stroke = Stroke::new(2.2, AMBER); // галочки и ползунки
        }
        v.widgets.inactive.weak_bg_fill = PANEL2;
        v.widgets.inactive.bg_fill = PANEL2;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, LINE);
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x24, 0x2F, 0x47);
        v.widgets.hovered.bg_fill = Color32::from_rgb(0x24, 0x2F, 0x47);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, MUTED);
        v.widgets.active.weak_bg_fill = Color32::from_rgb(0x2C, 0x39, 0x55);
        v.widgets.active.bg_fill = Color32::from_rgb(0x2C, 0x39, 0x55);
        v.widgets.active.bg_stroke = Stroke::new(1.0, AMBER);
    });
}

pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .fill(PANEL)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

pub fn title(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).font(bold(17.0)));
}

pub fn note(ui: &mut Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).size(13.5).color(MUTED));
}

pub fn primary(ui: &mut Ui, text: &str) -> Response {
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets;
        w.hovered.bg_stroke = Stroke::new(1.0, TEXT);
        ui.add(egui::Button::new(RichText::new(text).font(bold(15.0)).color(INK)).fill(AMBER).min_size(Vec2::new(0.0, 34.0)))
    })
    .inner
}

pub fn dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(10.0, 20.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.5, color);
}

pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["Б", "КБ", "МБ", "ГБ", "ТБ"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    match unit {
        0 => format!("{n} Б"),
        _ if value < 10.0 => format!("{value:.1} {}", UNITS[unit]),
        _ => format!("{value:.0} {}", UNITS[unit]),
    }
}
