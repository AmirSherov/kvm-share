//! Отправка файлов и список передач.

use std::sync::Arc;

use eframe::egui::{self, Align, CornerRadius, Layout, RichText, Stroke, Ui};

use super::settings::hotkey_name;
use super::theme::*;
use crate::hub::{Hub, LinkState, TransferState, TransferView, UiState};
use crate::transfer;
use crate::win::system;

pub fn show(ui: &mut Ui, hub: &Arc<Hub>, state: &UiState) {
    let connected = state.link == LinkState::Connected;
    let hovering = ui.input(|i| !i.raw.hovered_files.is_empty());
    let config = hub.config();
    egui::Frame::new()
        .fill(if hovering { AMBER.gamma_multiply(0.12) } else { PANEL })
        .stroke(Stroke::new(if hovering { 2.0 } else { 1.0 }, if hovering { AMBER } else { LINE }))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(18)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            title(ui, if hovering { "Отпустите, чтобы отправить" } else { "Перетащите сюда файлы или папки" });
            ui.label("Или скопируйте их (Ctrl+C) здесь и вставьте (Ctrl+V) на втором ПК, как обычно.");
            if config.edge_drop {
                note(ui, "Ещё можно дотащить файлы до края экрана, за которым стоит второй ПК.");
            }
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(connected, |ui| {
                    if primary(ui, "Выбрать файлы").clicked() {
                        pick(hub, false);
                    }
                    if ui.button("Выбрать папку").clicked() {
                        pick(hub, true);
                    }
                    if ui.button("Отправить скопированное").on_hover_text(hotkey_name(&config.hotkeys.send_files)).clicked()
                        && let Some(p) = hub.platform()
                    {
                        p.send_clipboard_files();
                    }
                });
                if ui.button("Открыть папку полученных").clicked() {
                    let dir = config.downloads();
                    let _ = std::fs::create_dir_all(&dir);
                    system::open_path(&dir);
                }
            });
        });
    ui.add_space(8.0);
    if state.transfers.is_empty() {
        note(ui, "Здесь появятся отправленные и полученные файлы.");
        return;
    }
    for t in &state.transfers {
        row(ui, hub, t);
    }
    if state.transfers.iter().any(|t| !t.is_running()) && ui.button("Очистить список").clicked() {
        hub.ui(|u| u.transfers.retain(TransferView::is_running));
    }
}

fn pick(hub: &Arc<Hub>, folder: bool) {
    let hub = hub.clone();
    std::thread::spawn(move || {
        let dialog = rfd::FileDialog::new().set_title("Отправить на второй ПК");
        if let Some(list) = if folder { dialog.pick_folders() } else { dialog.pick_files() } {
            transfer::push(&hub, list);
        }
    });
}

fn row(ui: &mut Ui, hub: &Arc<Hub>, t: &TransferView) {
    card(ui, |ui| {
        ui.horizontal(|ui| {
            let (mark, color) = if t.incoming { ("Получение", TEAL) } else { ("Отправка", AMBER) };
            ui.label(RichText::new(mark).color(color).size(13.5));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if t.is_running() {
                    if ui.button("Отменить").clicked() {
                        transfer::cancel(hub, t.id, t.incoming);
                    }
                } else if let Some(path) = &t.path
                    && ui.button("Показать в папке").clicked()
                {
                    system::reveal(path);
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.add(egui::Label::new(RichText::new(&t.title).font(bold(15.0))).truncate());
                });
            });
        });
        let speed = || format!("{}/с", bytes(t.speed() as u64));
        let text = match &t.state {
            TransferState::Waiting => "Подготовка".to_string(),
            TransferState::Active if t.total > 0 => {
                let left = (t.total.saturating_sub(t.done)) as f64 / t.speed().max(1.0);
                format!("{} из {}  ·  {}  ·  осталось {}", bytes(t.done), bytes(t.total), speed(), duration(left))
            }
            TransferState::Active => format!("{}  ·  {}", bytes(t.done), speed()),
            TransferState::Reconnecting => "Связь прервалась, продолжу после подключения".into(),
            TransferState::Done => format!("Готово  ·  {}", bytes(t.done)),
            TransferState::Failed(e) => format!("Не завершено: {e}"),
            TransferState::Cancelled => "Отменено".into(),
        };
        if t.is_running() && t.total > 0 {
            let color = if t.incoming { TEAL } else { AMBER };
            ui.add(egui::ProgressBar::new(t.done as f32 / t.total as f32).desired_height(6.0).fill(color));
        }
        let color = if matches!(t.state, TransferState::Failed(_)) { RED } else { MUTED };
        ui.label(RichText::new(text).size(13.5).color(color));
    });
}

fn duration(seconds: f64) -> String {
    match seconds as u64 {
        s @ 0..60 => format!("{} с", s.max(1)),
        s @ 60..3600 => format!("{} мин", s / 60),
        s => format!("{} ч {} мин", s / 3600, s % 3600 / 60),
    }
}
