//! Настройки.

use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, Ui};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, GetKeyNameTextW, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW};

use super::theme::*;
use crate::config::{Config, Hotkey, Mods, Role};
use crate::engine::{is_modifier, vk};
use crate::hub::Hub;
use crate::win::{driver, monitor, system};

pub struct State {
    autostart: bool,
    elevated: bool,
    name: String,
    port: String,
    recording: Option<usize>,
    confirm_unpair: bool,
    /// Когда последний раз проверяли, стоит ли наш драйвер монитора.
    driver: (bool, Instant),
}

pub fn hotkey_name(h: &Hotkey) -> String {
    if h.vk == 0 {
        return "не задано".into();
    }
    let mut parts = Vec::new();
    for (on, name) in [(h.mods.ctrl, "Ctrl"), (h.mods.alt, "Alt"), (h.mods.shift, "Shift"), (h.mods.win, "Win")] {
        if on {
            parts.push(name.to_string());
        }
    }
    parts.push(match h.vk {
        0x30..=0x39 | 0x41..=0x5A => char::from(h.vk as u8).to_string(),
        0x70..=0x87 => format!("F{}", h.vk - 0x6F),
        code => unsafe {
            let scan = MapVirtualKeyW(code as u32, MAPVK_VK_TO_VSC_EX);
            let extended = (scan >> 8 != 0) as i32;
            let mut buffer = [0u16; 64];
            let n = GetKeyNameTextW(((scan & 0xFF) << 16) as i32 | extended << 24, &mut buffer);
            if n > 0 { String::from_utf16_lossy(&buffer[..n as usize]) } else { format!("клавиша {code}") }
        },
    });
    parts.join("+")
}

/// Какое сочетание зажато прямо сейчас.
fn pressed_combo() -> Option<Hotkey> {
    let down = |code: u16| unsafe { GetAsyncKeyState(code as i32) as u16 & 0x8000 != 0 };
    let any = |codes: &[u16]| codes.iter().any(|c| down(*c));
    // С 0x08: коды ниже — кнопки мыши.
    let key = (0x08u16..0xFF).find(|c| !is_modifier(*c) && *c != 0x14 && down(*c))?;
    Some(Hotkey { vk: key, mods: Mods { ctrl: any(&vk::CTRL), alt: any(&vk::ALT), shift: any(&vk::SHIFT), win: any(&vk::WIN) } })
}

impl State {
    pub fn new(hub: &Hub) -> Self {
        let c = hub.config();
        Self {
            autostart: system::autostart_enabled(),
            elevated: system::is_elevated(),
            name: c.name,
            port: c.port.to_string(),
            recording: None,
            confirm_unpair: false,
            driver: (driver::is_ours(), Instant::now()),
        }
    }

    pub fn show(&mut self, ui: &mut Ui, hub: &Arc<Hub>, role: Role) {
        let before = hub.config();
        let mut c = before.clone();
        if role == Role::Main {
            card(ui, |ui| mouse(ui, &mut c));
            ui.add_space(6.0);
        }
        card(ui, |ui| {
            title(ui, "Буфер обмена и файлы");
            ui.checkbox(&mut c.sync_clipboard, "Общий буфер обмена: текст и картинки");
            ui.checkbox(&mut c.sync_clipboard_files, "Копирование и вставка файлов между ПК");
            ui.checkbox(&mut c.edge_drop, "Отправка файлов перетаскиванием к краю экрана");
            ui.horizontal(|ui| {
                ui.label("Полученные файлы:");
                ui.add(egui::Label::new(RichText::new(c.downloads().display().to_string()).color(MUTED)).truncate());
            });
            if ui.button("Изменить папку").clicked() {
                let hub = hub.clone();
                std::thread::spawn(move || {
                    if let Some(dir) = rfd::FileDialog::new().set_directory(hub.config().downloads()).pick_folder() {
                        hub.update_config(|c| c.download_dir = Some(dir));
                        hub.ui(|_| {});
                    }
                });
            }
        });
        ui.add_space(6.0);
        card(ui, |ui| self.hotkeys(ui, &mut c, role));
        ui.add_space(6.0);
        card(ui, |ui| self.system(ui, hub, &mut c, role));
        ui.add_space(6.0);
        card(ui, |ui| self.devices(ui, hub, &c, role));

        if c != before {
            hub.update_config(|now| *now = c);
        }
    }

    fn hotkeys(&mut self, ui: &mut Ui, c: &mut Config, role: Role) {
        title(ui, "Горячие клавиши");
        let hk = &mut c.hotkeys;
        let list = [
            ("Перейти на другой ПК и обратно", &mut hk.toggle, true),
            ("Отправить скопированные файлы", &mut hk.send_files, false),
            ("Закрепить курсор на текущем экране", &mut hk.lock, true),
            ("Режим игры", &mut hk.game, true),
            ("Второй ПК как монитор и обратно", &mut hk.monitor, false),
            ("Выйти из программы", &mut hk.quit, true),
        ];
        egui::Grid::new("hotkeys").num_columns(3).spacing([18.0, 8.0]).show(ui, |ui| {
            for (i, (name, slot, main_only)) in list.into_iter().enumerate() {
                if main_only && role != Role::Main {
                    continue;
                }
                ui.label(name);
                let recording = self.recording == Some(i);
                let text = if recording { "Нажмите сочетание…".to_string() } else { hotkey_name(slot) };
                if ui.add(egui::Button::new(text).selected(recording).min_size(egui::vec2(170.0, 0.0))).clicked() {
                    self.recording = if recording { None } else { Some(i) };
                }
                if slot.vk != 0 && ui.small_button("Убрать").clicked() {
                    *slot = Hotkey::default();
                }
                ui.end_row();
                if recording {
                    ui.ctx().request_repaint_after(Duration::from_millis(30));
                    const ESC: u16 = 0x1B;
                    match pressed_combo() {
                        Some(h) if h.vk == ESC => self.recording = None,
                        // Одиночная буква перестала бы печататься во всех программах.
                        Some(h) if h.mods != Mods::default() || (0x70..=0x87).contains(&h.vk) || matches!(h.vk, 0x13 | 0x91) => {
                            *slot = h;
                            self.recording = None;
                        }
                        _ => {}
                    }
                }
            }
        });
        if self.recording.is_some() {
            note(ui, "Подойдёт F1–F24, Pause, Scroll Lock или сочетание с Ctrl, Alt, Shift или Win. Esc — отмена.");
        }
        if role == Role::Main {
            note(ui, "Режим игры передаёт движение мыши как есть и не выпускает курсор со второго ПК.");
        }
    }

    fn system(&mut self, ui: &mut Ui, hub: &Arc<Hub>, c: &mut Config, role: Role) {
        title(ui, "Программа");
        if ui.checkbox(&mut self.autostart, "Запускать вместе с Windows").changed()
            && let Err(e) = system::set_autostart(self.autostart)
        {
            self.autostart = !self.autostart;
            hub.ui(|u| u.error = Some(format!("Не удалось изменить автозапуск: {e}")));
        }
        ui.checkbox(&mut c.lock_together, match role {
            Role::Main => "Блокировать второй ПК вместе с этим",
            Role::Controlled => "Разрешить главному ПК блокировать этот вместе с собой",
        });
        ui.horizontal(|ui| {
            ui.label("Имя этого ПК");
            let edit = ui.add(egui::TextEdit::singleline(&mut self.name).char_limit(40).desired_width(200.0));
            if edit.lost_focus() && !self.name.trim().is_empty() {
                c.name = self.name.trim().to_string();
            }
            ui.label("Порт");
            let edit = ui.add(egui::TextEdit::singleline(&mut self.port).char_limit(5).desired_width(60.0));
            if edit.lost_focus() {
                match self.port.parse::<u16>() {
                    Ok(p) if p >= 1024 => c.port = p,
                    _ => self.port = c.port.to_string(),
                }
            }
        });
        if self.elevated {
            note(ui, "Работает с правами администратора: управление действует и в окнах, запущенных от администратора.");
        } else {
            ui.horizontal_wrapped(|ui| {
                if ui.button("Перезапустить от имени администратора").clicked() {
                    let args = format!("--replace --config-dir \"{}\"", hub.dir.display());
                    let hub = hub.clone();
                    std::thread::spawn(move || {
                        if system::run_elevated(&args) {
                            system::quit(&hub);
                        }
                    });
                }
                note(ui, "Нужно, чтобы управлять окнами, запущенными от администратора.");
            });
        }
    }

    fn devices(&mut self, ui: &mut Ui, hub: &Arc<Hub>, c: &Config, role: Role) {
        title(ui, "Устройства");
        ui.label(match role {
            Role::Main => "Этот ПК главный.",
            Role::Controlled => "Этим ПК управляют.",
        });
        ui.horizontal_wrapped(|ui| {
            if ui.button("Поменять роль").clicked() {
                let hub = hub.clone();
                std::thread::spawn(move || {
                    hub.close_pairing();
                    hub.update_config(|c| c.role = None);
                });
            }
            if let Some(peer) = &c.peer {
                if !self.confirm_unpair {
                    if ui.button(format!("Забыть «{}»", peer.name)).clicked() {
                        self.confirm_unpair = true;
                    }
                } else {
                    ui.label("Для нового подключения понадобится код. Забыть?");
                    if ui.button(RichText::new("Забыть").color(RED)).clicked() {
                        self.confirm_unpair = false;
                        let hub = hub.clone();
                        std::thread::spawn(move || hub.unpair(true));
                    }
                    if ui.button("Отмена").clicked() {
                        self.confirm_unpair = false;
                    }
                }
            }
            if ui.button("Открыть журнал").clicked() {
                system::open_path(&crate::logger::path());
            }
        });
        if self.driver.1.elapsed() > Duration::from_secs(2) {
            self.driver = (driver::is_ours(), Instant::now());
        }
        if self.driver.0 {
            ui.horizontal_wrapped(|ui| {
                if ui.button("Удалить драйвер монитора").clicked() {
                    monitor::uninstall_driver(hub);
                }
                note(ui, "Нужен только для режима «Монитор этого ПК».");
            });
        }
        note(ui, concat!("KVM Share ", env!("CARGO_PKG_VERSION")));
    }
}

fn mouse(ui: &mut Ui, c: &mut Config) {
    title(ui, "Мышь и переход между экранами");
    ui.horizontal(|ui| {
        ui.add(egui::Slider::new(&mut c.speed, 0.3..=3.0).step_by(0.05).fixed_decimals(2));
        ui.label("Скорость курсора на втором ПК");
    });
    ui.horizontal(|ui| {
        ui.add(egui::Slider::new(&mut c.switch_delay_ms, 0..=1000).step_by(50.0).suffix(" мс"));
        ui.label("Задержка у края перед переходом");
    });
    ui.horizontal(|ui| {
        ui.add(egui::Slider::new(&mut c.corner_guard, 0..=200).suffix(" пикс."));
        ui.label("Не переходить в углах экрана");
    });
    ui.checkbox(&mut c.whole_edge, "Переходить через всю грань, даже если экраны разной высоты");
    ui.checkbox(&mut c.block_in_fullscreen, "Не переходить, пока открыта полноэкранная игра");
}
