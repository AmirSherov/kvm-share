//! Схема экранов: второй ПК перетаскивается мышью туда, где он стоит на столе.

use std::sync::Arc;

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2, pos2, vec2};

use super::theme::*;
use crate::config::Role;
use crate::geometry::{Desktop, Placement, RectF, Side, default_placement, snap};
use crate::hub::{Hub, UiState};
use crate::win::input;

#[derive(Default)]
pub struct State {
    /// Перетаскивание: текущее место и вид схемы на момент его начала.
    drag: Option<(Placement, View)>,
}

#[derive(Clone, Copy)]
struct View {
    scale: f32,
    origin: Vec2,
}

impl View {
    fn fit(rects: &[RectF], area: Rect) -> Self {
        let (mut lo, mut hi) = (pos2(f32::MAX, f32::MAX), pos2(f32::MIN, f32::MIN));
        for r in rects {
            lo = lo.min(pos2(r.x as f32, r.y as f32));
            hi = hi.max(pos2((r.x + r.w) as f32, (r.y + r.h) as f32));
        }
        let size = hi - lo;
        // Поля вокруг, чтобы экран было куда перетащить.
        let scale = (area.width() * 0.72 / size.x).min(area.height() * 0.62 / size.y);
        Self { scale, origin: area.center() - lo.to_vec2() * scale - size * scale / 2.0 - area.min }
    }
    fn rect(&self, r: &RectF, area: Rect) -> Rect {
        let min: Pos2 = area.min + self.origin + vec2(r.x as f32, r.y as f32) * self.scale;
        Rect::from_min_size(min, vec2(r.w as f32, r.h as f32) * self.scale)
    }
}

impl State {
    pub fn show(&mut self, ui: &mut Ui, hub: &Arc<Hub>, state: &UiState, role: Role) {
        match role {
            Role::Main => self.editor(ui, hub, state),
            Role::Controlled => controlled(ui, state),
        }
    }

    fn editor(&mut self, ui: &mut Ui, hub: &Arc<Hub>, state: &UiState) {
        let (Some(layout), Some(remote)) = (hub.layout(), &state.remote) else {
            ui.spinner();
            return;
        };
        ui.label("Перетащите экраны второго ПК туда, где они стоят на столе. Курсор будет переходить через общую грань.");
        let height = (ui.available_height() - 110.0).max(240.0);
        let (area, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        let painter = ui.painter_at(area);
        painter.rect(area, CornerRadius::same(12), PANEL, Stroke::new(1.0, LINE), StrokeKind::Inside);

        let placement = self.drag.map_or(layout.placement, |(p, _)| p);
        let locals = layout.local_rects();
        let view = self.drag.map_or_else(|| {
            let all: Vec<_> = locals.iter().chain(&layout.remote_rects()).copied().collect();
            View::fit(&all, area)
        }, |(_, v)| v);

        monitors(&painter, &locals, &layout.local, view, area, AMBER, &hub.config().name);
        if self.drag.is_some() {
            // Тень — куда экраны встанут, если отпустить.
            for r in layout.remote_rects_at(snap(&layout.local, remote, placement)) {
                painter.rect_stroke(view.rect(&r, area).shrink(1.5), CornerRadius::same(6), Stroke::new(1.5, TEAL.gamma_multiply(0.6)), StrokeKind::Inside);
            }
        }
        let remotes = layout.remote_rects_at(placement);
        monitors(&painter, &remotes, remote, view, area, TEAL, &state.peer_name);

        for (i, r) in remotes.iter().enumerate() {
            let response = ui
                .interact(view.rect(r, area).intersect(area), ui.id().with(("remote", i)), Sense::drag())
                .on_hover_cursor(egui::CursorIcon::Grab);
            if response.dragged() {
                let d = response.drag_delta() / view.scale;
                self.drag = Some((Placement { x: placement.x + d.x as f64, y: placement.y + d.y as f64 }, view));
            }
            if response.drag_stopped() {
                self.drag = None;
                place(hub, snap(&layout.local, remote, placement));
            }
        }

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            for (side, name) in [(Side::Left, "Слева"), (Side::Right, "Справа"), (Side::Top, "Сверху"), (Side::Bottom, "Снизу")] {
                if ui.button(name).clicked() {
                    place(hub, default_placement(&layout.local, remote, side));
                }
            }
            ui.add_space(8.0);
            let hotkey = super::settings::hotkey_name(&hub.config().hotkeys.toggle);
            let text = if state.engaged { "Вернуть управление" } else { "Перейти на второй ПК" };
            if primary(ui, text).on_hover_text(hotkey).clicked() {
                input::request_toggle();
            }
        });
        if state.locked {
            ui.label(RichText::new("Курсор закреплён на текущем экране").color(AMBER));
        }
        if state.game {
            ui.label(RichText::new("Включён режим игры: движение мыши передаётся как есть").color(AMBER));
        }
    }
}

fn place(hub: &Arc<Hub>, placement: Placement) {
    hub.update_config(|c| c.placement = Some(placement));
    hub.layout_changed();
}

fn monitors(p: &egui::Painter, rects: &[RectF], desktop: &Desktop, view: View, area: Rect, color: Color32, name: &str) {
    for (r, m) in rects.iter().zip(&desktop.monitors) {
        let rect = view.rect(r, area).shrink(1.5);
        p.rect(rect, CornerRadius::same(6), color.gamma_multiply(0.16), Stroke::new(1.5, color), StrokeKind::Inside);
        let clip = p.with_clip_rect(rect.shrink(4.0).intersect(area));
        let size = (rect.width() / 13.0).clamp(10.0, 17.0);
        if m.primary {
            clip.text(rect.center() - vec2(0.0, size * 0.7), Align2::CENTER_CENTER, name, bold(size), TEXT);
        }
        let scale = if m.scale == 100 { String::new() } else { format!(", {}%", m.scale) };
        let text = format!("{}×{}{scale}", m.rect.w, m.rect.h);
        clip.text(rect.center() + vec2(0.0, size * 0.7), Align2::CENTER_CENTER, text, FontId::proportional(size * 0.8), MUTED);
    }
}

fn controlled(ui: &mut Ui, state: &UiState) {
    card(ui, |ui| {
        title(ui, &format!("Этим ПК управляет «{}»", state.peer_name));
        ui.label("Подведите там курсор к нужному краю экрана, и он появится здесь.");
        note(ui, "Расположение экранов настраивается на главном ПК.");
    });
    ui.add_space(6.0);
    let (area, _) = ui.allocate_exact_size(vec2(ui.available_width(), 230.0), Sense::hover());
    let rects: Vec<RectF> = state
        .local
        .monitors
        .iter()
        .map(|m| RectF { x: m.rect.x as f64, y: m.rect.y as f64, w: m.rect.w as f64, h: m.rect.h as f64 })
        .collect();
    if !rects.is_empty() {
        monitors(&ui.painter_at(area), &rects, &state.local, View::fit(&rects, area), area, TEAL, "Этот ПК");
    }
}
