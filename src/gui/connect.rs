//! Выбор роли, поиск второго ПК и ввод кода.

use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, RichText, Sense, Stroke, StrokeKind, Ui, vec2};

use super::theme::*;
use crate::config::Role;
use crate::hub::{ConnectRequest, Hub, LinkState, UiState};
use crate::net::local_addresses;
use crate::win::system;

#[derive(Default)]
pub struct State {
    code: String,
    address: String,
    addresses: Vec<String>,
    checked: Option<Instant>,
    firewall: Arc<std::sync::Mutex<Option<bool>>>,
}

pub fn choose_role(ui: &mut Ui, hub: &Arc<Hub>) {
    ui.add_space(ui.available_height() * 0.12);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new("Одна мышь и клавиатура на два компьютера").font(bold(26.0)));
        ui.add_space(4.0);
        ui.label(RichText::new("Запустите программу на обоих ПК и выберите, кто из них кто").color(MUTED));
        ui.add_space(26.0);
    });
    let width = (ui.available_width().min(760.0) - 16.0) / 2.0;
    ui.horizontal(|ui| {
        ui.add_space((ui.available_width() - width * 2.0 - 16.0).max(0.0) / 2.0);
        ui.spacing_mut().item_spacing.x = 16.0;
        let cards = [
            (Role::Main, "Это главный ПК", "Мышь и клавиатура подключены\nк нему и управляют обоими", AMBER),
            (Role::Controlled, "Этим ПК управляют", "Он получает мышь, клавиатуру\nи файлы от главного", TEAL),
        ];
        for (role, name, text, color) in cards {
            if role_card(ui, width, name, text, color) {
                hub.update_config(|c| c.role = Some(role));
                if role == Role::Main && hub.config().peer.is_none() {
                    hub.open_pairing();
                }
            }
        }
    });
}

fn role_card(ui: &mut Ui, width: f32, name: &str, text: &str, color: Color32) -> bool {
    let (rect, response) = ui.allocate_exact_size(vec2(width, 210.0), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, name));
    let active = response.hovered() || response.has_focus();
    let p = ui.painter();
    p.rect(rect, CornerRadius::same(14), if active { PANEL2 } else { PANEL }, Stroke::new(if active { 2.0 } else { 1.0 }, if active { color } else { LINE }), StrokeKind::Inside);
    // Монитор на подставке.
    let screen = egui::Rect::from_center_size(rect.center_top() + vec2(0.0, 62.0), vec2(92.0, 56.0));
    p.rect(screen, CornerRadius::same(6), color.gamma_multiply(0.18), Stroke::new(2.0, color), StrokeKind::Inside);
    p.vline(screen.center().x, screen.bottom()..=screen.bottom() + 9.0, Stroke::new(3.0, color));
    p.hline(screen.center().x - 18.0..=screen.center().x + 18.0, screen.bottom() + 9.0, Stroke::new(3.0, color));
    p.text(rect.center_top() + vec2(0.0, 128.0), Align2::CENTER_CENTER, name, bold(18.0), TEXT);
    p.text(rect.center_top() + vec2(0.0, 146.0), Align2::CENTER_TOP, text, FontId::proportional(14.0), MUTED);
    response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

impl State {
    pub fn show(&mut self, ui: &mut Ui, hub: &Arc<Hub>, state: &UiState, role: Role) {
        match role {
            Role::Main => self.main(ui, hub, state),
            Role::Controlled => self.controlled(ui, hub, state),
        }
    }

    fn main(&mut self, ui: &mut Ui, hub: &Arc<Hub>, state: &UiState) {
        let config = hub.config();
        self.check_environment(ui.ctx());
        if let Some(code) = &state.code {
            card(ui, |ui| {
                title(ui, "Подключите второй ПК");
                ui.add_space(4.0);
                ui.label("Запустите на нём KVM Share, выберите «Этим ПК управляют» и введите этот код:");
                ui.add_space(8.0);
                digits(ui, code);
                ui.add_space(8.0);
                note(ui, format!("Этот ПК виден в сети как «{}»", config.name));
                if !self.addresses.is_empty() {
                    note(ui, format!("Если он не находится сам, введите адрес: {}", self.addresses.join(" или ")));
                }
                if let Some(peer) = &config.peer
                    && ui.button(format!("Отмена, ждать «{}»", peer.name)).clicked()
                {
                    hub.close_pairing();
                }
            });
        } else if let Some(peer) = &config.peer {
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    title(ui, &format!("Жду «{}»", peer.name));
                });
                ui.label("Он подключится сам, как только включится и запустит KVM Share.");
                ui.add_space(6.0);
                if ui.button("Подключить другой ПК").clicked() {
                    hub.open_pairing();
                }
            });
        } else {
            card(ui, |ui| {
                title(ui, "Второй ПК не подключён");
                if primary(ui, "Показать код").clicked() {
                    hub.open_pairing();
                }
            });
        }
        ui.add_space(6.0);
        self.firewall_card(ui);
    }

    fn check_environment(&mut self, ctx: &egui::Context) {
        if self.checked.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) {
            self.checked = Some(Instant::now());
            self.addresses = local_addresses().into_iter().take(2).collect();
            let (slot, ctx) = (self.firewall.clone(), ctx.clone());
            // netsh отвечает не мгновенно — не задерживаем окно.
            std::thread::spawn(move || {
                let allowed = system::firewall_allowed();
                if slot.lock().unwrap().replace(allowed) != Some(allowed) {
                    ctx.request_repaint();
                }
            });
        }
        ctx.request_repaint_after(Duration::from_secs(5));
    }

    fn firewall_card(&self, ui: &mut Ui) {
        if *self.firewall.lock().unwrap() != Some(false) {
            return;
        }
        card(ui, |ui| {
            title(ui, "Брандмауэр может мешать подключению");
            ui.label("Разрешите KVM Share принимать подключения из локальной сети. Windows спросит подтверждение администратора.");
            ui.add_space(4.0);
            if primary(ui, "Разрешить в брандмауэре").clicked() {
                std::thread::spawn(|| system::run_elevated("--allow-firewall"));
            }
        });
    }

    fn controlled(&mut self, ui: &mut Ui, hub: &Arc<Hub>, state: &UiState) {
        let peer = hub.config().peer;
        let connect = |address: String, code: Option<String>| {
            *hub.connect_request.lock().unwrap() = Some(ConnectRequest { address, code });
        };
        if let LinkState::NeedCode { address, name } = &state.link {
            card(ui, |ui| {
                title(ui, &format!("Введите код с экрана «{name}»"));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.code)
                            .font(FontId::monospace(26.0))
                            .char_limit(6)
                            .desired_width(130.0)
                            .hint_text(RichText::new("000000").color(LINE)),
                    );
                    self.code.retain(|c| c.is_ascii_digit());
                    if self.code.is_empty() && !edit.has_focus() && ui.memory(|m| m.focused().is_none()) {
                        edit.request_focus();
                    }
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let ready = self.code.len() == 6;
                    let clicked = ui.add_enabled_ui(ready, |ui| primary(ui, "Подключиться").clicked()).inner;
                    if ready && (clicked || enter) {
                        connect(address.clone(), Some(std::mem::take(&mut self.code)));
                    }
                    if ui.button("Назад").clicked() {
                        self.code.clear();
                        hub.ui(|u| {
                            u.link = LinkState::Searching;
                            u.error = None;
                        });
                    }
                });
                note(ui, "Код нужен один раз. Дальше ПК узнают друг друга сами, а всё общение между ними шифруется.");
            });
            return;
        }

        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spinner();
                title(ui, &match &peer {
                    Some(p) => format!("Ищу «{}» в сети", p.name),
                    None => "Ищу главный ПК в сети".to_string(),
                });
            });
            let known = peer.as_ref().map(|p| p.key.as_str());
            for found in state.found.iter().filter(|f| Some(f.key.as_str()) != known) {
                ui.horizontal(|ui| {
                    dot(ui, TEAL);
                    ui.label(RichText::new(&found.name).font(bold(15.0)));
                    ui.label(RichText::new(&found.address).color(MUTED));
                    if primary(ui, "Подключиться").clicked() {
                        connect(found.address.clone(), None);
                    }
                });
            }
            if state.found.is_empty() && peer.is_none() {
                note(ui, "Запустите KVM Share на главном ПК. Оба компьютера должны быть в одной сети.");
            }
        });
        ui.add_space(6.0);
        card(ui, |ui| {
            title(ui, "Подключиться по адресу");
            ui.horizontal(|ui| {
                let edit = ui.add(egui::TextEdit::singleline(&mut self.address).hint_text(RichText::new("192.168.1.50").color(MUTED.gamma_multiply(0.6))).desired_width(210.0));
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let ready = !self.address.trim().is_empty() && !matches!(state.link, LinkState::Connecting(_));
                if ui.add_enabled(ready, egui::Button::new("Подключиться")).clicked() || (enter && ready) {
                    connect(self.address.trim().to_string(), None);
                }
            });
            note(ui, "Адрес показан на главном ПК под кодом.");
        });
    }
}

/// Код крупными цифрами в отдельных клетках.
fn digits(ui: &mut Ui, code: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        for (i, c) in code.chars().enumerate() {
            if i == 3 {
                ui.add_space(10.0);
            }
            let (rect, _) = ui.allocate_exact_size(vec2(46.0, 58.0), Sense::hover());
            ui.painter().rect(rect, CornerRadius::same(8), PANEL2, Stroke::new(1.0, LINE), StrokeKind::Inside);
            ui.painter().text(rect.center(), Align2::CENTER_CENTER, c, bold(32.0), AMBER);
        }
    });
}
