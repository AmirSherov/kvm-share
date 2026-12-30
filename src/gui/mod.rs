//! Окно программы.

mod connect;
mod files;
mod layout;
mod settings;
pub mod theme;

use std::sync::Arc;

use eframe::egui::{self, Align, Layout, RichText, Stroke, vec2};

use crate::config::Role;
use crate::hub::{Hub, LinkState, MonitorState, UiState};
use crate::win::system;
use theme::*;

#[derive(Clone, Copy, PartialEq, Default)]
enum Tab {
    #[default]
    Screens,
    Files,
    Settings,
}

struct App {
    hub: Arc<Hub>,
    tab: Tab,
    connect: connect::State,
    layout: layout::State,
    settings: settings::State,
}

/// Открыть окно и вернуться, когда его закроют. Пока программа в трее, окна
/// нет совсем: оно не занимает ни процессор, ни видеопамять.
pub fn run(hub: &Arc<Hub>) -> Result<(), String> {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon.png")).unwrap_or_default();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("KVM Share")
            .with_inner_size(vec2(860.0, 640.0))
            .with_min_inner_size(vec2(640.0, 480.0))
            .with_icon(icon),
        centered: true,
        run_and_return: true,
        ..Default::default()
    };
    let app_hub = hub.clone();
    let result = eframe::run_native(
        "KVM Share",
        options,
        Box::new(move |cc| {
            install(&cc.egui_ctx);
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(RawWindowHandle::Win32(h)) = cc.window_handle().map(|h| h.as_raw()) {
                system::set_main_window(h.hwnd.get());
            }
            let ctx = cc.egui_ctx.clone();
            app_hub.set_repaint(Some(Box::new(move || ctx.request_repaint())));
            Ok(Box::new(App {
                settings: settings::State::new(&app_hub),
                hub: app_hub,
                tab: Tab::default(),
                connect: Default::default(),
                layout: Default::default(),
            }))
        }),
    );
    system::set_main_window(0);
    hub.set_repaint(None);
    result.map_err(|e| e.to_string())
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        let dropped: Vec<_> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if !dropped.is_empty() {
            crate::win::input::push_paths(&self.hub, dropped);
            self.tab = Tab::Files;
        }

        let state = self.hub.peek().clone();
        let role = self.hub.config().role;
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG).inner_margin(22))
            .show(ctx, |ui| match role {
                None => connect::choose_role(ui, &self.hub),
                Some(role) => {
                    self.header(ui, &state, role);
                    ui.add_space(12.0);
                    egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| self.body(ui, &state, role));
                }
            });
    }
}

impl App {
    fn header(&mut self, ui: &mut egui::Ui, state: &UiState, role: Role) {
        ui.horizontal(|ui| {
            for (tab, name) in [(Tab::Screens, "Экраны"), (Tab::Files, "Файлы"), (Tab::Settings, "Настройки")] {
                let selected = self.tab == tab;
                let text = RichText::new(name).font(bold(16.0)).color(if selected { TEXT } else { MUTED });
                let button = ui.add(egui::Button::new(text).fill(egui::Color32::TRANSPARENT).stroke(Stroke::NONE));
                if selected {
                    let r = button.rect;
                    ui.painter().hline(r.x_range().shrink(12.0), r.bottom(), Stroke::new(2.5, AMBER));
                }
                if button.clicked() {
                    self.tab = tab;
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (color, text) = status(state, role);
                ui.label(RichText::new(text).size(14.0).color(TEXT));
                dot(ui, color);
            });
        });
    }

    fn body(&mut self, ui: &mut egui::Ui, state: &UiState, role: Role) {
        if let Some(error) = &state.error {
            egui::Frame::new().fill(RED.gamma_multiply(0.14)).stroke(Stroke::new(1.0, RED)).corner_radius(10).inner_margin(12).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(error);
                    if ui.small_button("Понятно").clicked() {
                        self.hub.ui(|u| u.error = None);
                    }
                });
            });
            ui.add_space(6.0);
        }
        match self.tab {
            Tab::Screens if state.link == LinkState::Connected => self.layout.show(ui, &self.hub, state, role),
            Tab::Screens => self.connect.show(ui, &self.hub, state, role),
            Tab::Files => files::show(ui, &self.hub, state),
            Tab::Settings => self.settings.show(ui, &self.hub, role),
        }
    }
}

fn status(state: &UiState, role: Role) -> (egui::Color32, String) {
    match &state.link {
        LinkState::Connected => {
            let place = match (role, state.engaged) {
                (Role::Main, _) if state.monitor.state == MonitorState::Active => format!("«{}» — второй монитор", state.peer_name),
                (Role::Controlled, _) if state.monitor.showing => format!("Монитор «{}»", state.peer_name),
                (Role::Main, true) => format!("Управляете «{}»", state.peer_name),
                (Role::Controlled, true) => format!("Управляет «{}»", state.peer_name),
                _ => format!("«{}» на связи", state.peer_name),
            };
            let latency = state.latency_us.map(|us| format!("  ·  {:.1} мс", us as f64 / 1000.0)).unwrap_or_default();
            (TEAL, place + &latency)
        }
        LinkState::Waiting => (AMBER, "Жду второй ПК".into()),
        LinkState::Searching => (AMBER, "Ищу главный ПК".into()),
        LinkState::Connecting(_) => (AMBER, "Подключаюсь".into()),
        LinkState::NeedCode { .. } => (AMBER, "Нужен код".into()),
        LinkState::Idle => (MUTED, "Нет связи".into()),
    }
}
