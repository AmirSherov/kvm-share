//! Режим «второй монитор» на главном ПК: следит, чтобы виртуальный монитор
//! был включён ровно тогда, когда второй ПК может его показать.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::{display, driver, screens, system};
use crate::config::{Config, Mode, Role};
use crate::geometry::{Desktop, Layout, Monitor, Placement, Rect};
use crate::hub::{Hub, MonitorState};
use crate::proto::Ctl;

const STEP: Duration = Duration::from_millis(250);
/// Короткий обрыв связи не должен разбрасывать окна по экранам.
const LOST: Duration = Duration::from_secs(8);
/// Столько монитор должен быть выключен в самой Windows, чтобы это сочли решением пользователя.
const SWITCHED_OFF: Duration = Duration::from_secs(4);
const RETRY: Duration = Duration::from_secs(5);

pub fn start(hub: &Arc<Hub>) {
    let hub = hub.clone();
    thread::spawn(move || {
        display::detach_leftover();
        let mut keeper = Keeper::default();
        while !hub.is_stopping() {
            keeper.step(&hub);
            thread::sleep(STEP);
        }
    });
}

#[derive(Default)]
struct Keeper {
    /// Экран второго ПК, под который включён монитор.
    size: Option<(u32, u32)>,
    /// Сессия, которой уже сказали показывать картинку.
    told: Option<u64>,
    lost: Option<Instant>,
    off_since: Option<Instant>,
    retry: Option<Instant>,
}

fn set_state(hub: &Hub, state: MonitorState) {
    // Чтение без перерисовки: сюда попадаем четыре раза в секунду.
    let same = { hub.peek().monitor.state == state };
    if !same {
        hub.ui(|ui| ui.monitor.state = state);
    }
}

impl Keeper {
    fn turn_off(&mut self, hub: &Arc<Hub>) {
        if self.told.take().is_some() {
            hub.send(Ctl::Monitor(false));
        }
        hub.drop_video();
        if self.size.take().is_some() {
            display::detach();
            hub.screens_changed();
        }
        (self.lost, self.off_since, self.retry) = (None, None, None);
        hub.ui(|ui| (ui.monitor.rect, ui.monitor.missing_mode) = (None, None));
    }

    fn step(&mut self, hub: &Arc<Hub>) {
        let config = hub.config();
        if config.role != Some(Role::Main) || config.mode != Mode::Monitor {
            if self.size.is_some() || self.told.is_some() {
                self.turn_off(hub);
            }
            return set_state(hub, MonitorState::Off);
        }
        let session = hub.control.lock().unwrap().as_ref().map(|l| l.id);
        let screen = hub.peek().remote.as_ref().and_then(|d| d.primary()).map(|m| (m.rect.w as u32, m.rect.h as u32));
        let (Some(session), Some(screen)) = (session, screen) else {
            if self.size.is_some() && self.lost.get_or_insert_with(Instant::now).elapsed() > LOST {
                self.turn_off(hub);
            }
            return set_state(hub, MonitorState::Waiting);
        };
        self.lost = None;
        if hub.peek().monitor.state == MonitorState::Installing {
            self.size = None; // драйвер перезапустится, монитор включаем заново
            return;
        }
        if self.retry.is_some_and(|t| t.elapsed() < RETRY) {
            return;
        }
        let Some(found) = display::find() else {
            return set_state(hub, MonitorState::NeedDriver);
        };

        if self.size == Some(screen) && !found.attached {
            // Монитор отключили в параметрах Windows или через Win+P.
            if self.off_since.get_or_insert_with(Instant::now).elapsed() > SWITCHED_OFF {
                self.turn_off(hub);
                hub.set_mode(Mode::Share);
                hub.notify("Второй монитор выключен", "Windows отключила его. Включить снова можно в окне KVM Share");
            }
            return;
        }
        self.off_since = None;
        if self.size != Some(screen) {
            match turn_on(hub, &config, &found.name, screen) {
                Ok(()) => (self.size, self.retry) = (Some(screen), None),
                Err(e) => {
                    log::error!("второй монитор: {e}");
                    self.retry = Some(Instant::now());
                    return set_state(hub, MonitorState::Failed(e));
                }
            }
        }
        remember_place(hub, &found.name);
        if self.told != Some(session) && hub.send(Ctl::Monitor(true)) {
            self.told = Some(session);
        }
        set_state(hub, MonitorState::Active);
    }
}

fn turn_on(hub: &Arc<Hub>, config: &Config, name: &str, screen: (u32, u32)) -> Result<(), String> {
    let mode = display::best_mode(name, screen).ok_or("драйвер не сообщил ни одного режима экрана")?;
    let others = without(screens(), display::rect(name));
    let place = place(&others, mode, config.monitor_placement.or(config.placement));
    display::attach(name, place)?;
    log::info!("включён второй монитор {}×{}", mode.0, mode.1);
    let missing = (mode != screen && driver::is_ours()).then_some(screen).filter(|s| s.0 <= 4096 && s.1 <= 4096 && s.0 % 2 == 0 && s.1 % 2 == 0);
    hub.ui(|ui| ui.monitor.missing_mode = missing);
    hub.screens_changed();
    Ok(())
}

pub fn without(mut desktop: Desktop, rect: Option<Rect>) -> Desktop {
    desktop.monitors.retain(|m| Some(m.rect) != rect);
    desktop
}

/// Раскладка для схемы: обычные мониторы и виртуальный. Windows считает место
/// в пикселях без поправки на масштаб, поэтому масштаб у всех один.
pub fn layout(others: &Desktop, size: (i32, i32), wanted: Option<Placement>) -> Option<Layout> {
    let scale = others.primary()?.scale;
    let screen = Monitor { rect: Rect::new(0, 0, size.0, size.1), scale, primary: true };
    Some(Layout::new(others.clone(), Desktop { monitors: vec![screen] }, wanted))
}

fn place(others: &Desktop, mode: (u32, u32), wanted: Option<Placement>) -> Rect {
    let size = (mode.0 as i32, mode.1 as i32);
    let p = layout(others, size, wanted).map_or(Placement { x: 0.0, y: 0.0 }, |l| l.placement);
    Rect::new(p.x.round() as i32, p.y.round() as i32, size.0, size.1)
}

/// Монитор могли подвинуть и в параметрах Windows: запоминаем, где он сейчас.
fn remember_place(hub: &Hub, name: &str) {
    let rect = display::rect(name);
    if hub.peek().monitor.rect == rect {
        return;
    }
    hub.ui(|ui| ui.monitor.rect = rect);
    if let Some(r) = rect {
        hub.update_config(|c| c.monitor_placement = Some(Placement { x: r.x as f64, y: r.y as f64 }));
    }
}

/// Передвинуть монитор по команде из окна программы.
pub fn move_to(hub: &Arc<Hub>, to: Placement) {
    let hub = hub.clone();
    thread::spawn(move || {
        if let Err(e) = display::move_to(to.x.round() as i32, to.y.round() as i32) {
            hub.ui(|ui| ui.error = Some(e));
        }
    });
}

/// Установить драйвер (или добавить разрешение): Windows спросит подтверждение.
pub fn install_driver(hub: &Arc<Hub>) {
    let hub = hub.clone();
    thread::spawn(move || {
        set_state(&hub, MonitorState::Installing);
        let screen = hub.peek().remote.as_ref().and_then(|d| d.primary()).map(|m| m.rect);
        let args = screen.map_or("--install-display".to_string(), |r| format!("--install-display {}x{}", r.w, r.h));
        display::detach(); // монитор исчезнет на время перезапуска драйвера
        let result = system::run_elevated_and_wait(&args);
        // Монитор появляется не сразу после установки.
        let started = Instant::now();
        while result.is_ok() && display::find().is_none() && started.elapsed() < Duration::from_secs(15) {
            thread::sleep(STEP);
        }
        if result.is_ok() && display::find().is_none() {
            hub.ui(|ui| ui.error = Some("Драйвер установлен, но монитор не появился. Перезагрузите компьютер.".into()));
        }
        if let Err(e) = &result {
            log::error!("установка драйвера: {e}");
            hub.ui(|ui| ui.error = Some(format!("Драйвер не установлен: {e}")));
        }
        set_state(&hub, MonitorState::Waiting);
    });
}

pub fn uninstall_driver(hub: &Arc<Hub>) {
    let hub = hub.clone();
    thread::spawn(move || {
        hub.set_mode(Mode::Share);
        thread::sleep(STEP * 4); // монитор успевает выключиться
        if let Err(e) = system::run_elevated_and_wait("--remove-display") {
            hub.ui(|ui| ui.error = Some(format!("Драйвер не удалён: {e}")));
        }
        hub.ui(|_| {});
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desktop(list: &[(i32, i32, i32, i32)]) -> Desktop {
        let monitor = |(i, r): (usize, &(i32, i32, i32, i32))| Monitor { rect: Rect::new(r.0, r.1, r.2, r.3), scale: 150, primary: i == 0 };
        Desktop { monitors: list.iter().enumerate().map(monitor).collect() }
    }

    #[test]
    fn new_monitor_touches_the_others() {
        let one = desktop(&[(0, 0, 2560, 1440)]);
        assert_eq!(place(&one, (1920, 1080), None), Rect::new(2560, 180, 1920, 1080));
        assert_eq!(place(&one, (1920, 1080), Some(Placement { x: -1900.0, y: 0.0 })), Rect::new(-1920, 0, 1920, 1080));
        // Справа занято — встаёт дальше, а не поверх.
        let two = desktop(&[(0, 0, 1920, 1080), (1920, 0, 1920, 1080)]);
        assert_eq!(place(&two, (1920, 1080), None), Rect::new(3840, 0, 1920, 1080));
    }

    #[test]
    fn virtual_monitor_is_excluded_from_the_others() {
        let two = desktop(&[(0, 0, 1920, 1080), (1920, 0, 1280, 720)]);
        assert_eq!(without(two.clone(), Some(Rect::new(1920, 0, 1280, 720))).monitors.len(), 1);
        assert_eq!(without(two, None).monitors.len(), 2);
    }
}
