//! Конечный автомат главного ПК: чей сейчас ввод, где курсор и что отправить.
//!
//! Сюда приходят события из хуков, отсюда уходят решения «заглушить локально»
//! и список действий. Win32 здесь нет — поведение целиком проверяется тестами.

use std::time::{Duration, Instant};

use crate::config::{Hotkeys, Mods};
use crate::geometry::{Desktop, Layout, Side, exit_sides};
use crate::proto::{Button, Ctl, Key};

const LOCAL: u8 = 1;
const REMOTE: u8 = 2;
/// Если курсор не давил на край дольше этого времени, задержка идёт заново.
const PUSH_GAP: Duration = Duration::from_millis(250);
/// Насколько курсор может уползти от места парковки.
const DRIFT_LIMIT: i32 = 100;

#[derive(Clone, Debug)]
pub struct Settings {
    pub speed: f64,
    pub switch_delay: Duration,
    /// Углы экрана, где переход не срабатывает (кнопки «Закрыть» и «Пуск»).
    pub corner_guard: i32,
    pub whole_edge: bool,
    pub hotkeys: Hotkeys,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Send(Ctl),
    /// Переставить локальный курсор.
    Warp(i32, i32),
    /// Управление ушло на второй ПК (`true`) или вернулось.
    Engaged(bool),
    Locked(bool),
    GameMode(bool),
    SendFiles,
    Quit,
}

#[derive(Default, Debug)]
pub struct Verdict {
    /// Не отдавать событие локальной системе.
    pub swallow: bool,
    pub actions: Vec<Action>,
}

/// Что нужно знать о локальной системе в момент события.
pub trait Probe {
    /// Зажата ли клавиша на самом деле (GetAsyncKeyState).
    fn is_down(&self, vk: u16) -> bool;
    /// Переход сейчас нежелателен: на экране полноэкранная игра.
    fn is_blocked(&self) -> bool;
}

pub struct Engine {
    settings: Settings,
    local: Desktop,
    layout: Option<Layout>,
    remote_mode: bool,
    pos: (f64, f64),
    monitor: usize,
    /// Где был локальный курсор до перехода на второй ПК.
    left_at: (i32, i32),
    /// Кто «владеет» зажатой клавишей: отпускание уйдёт туда же, куда нажатие.
    keys: [u8; 256],
    buttons: [u8; 5],
    locked: bool,
    game: bool,
    push_started: Option<Instant>,
    push_last: Option<Instant>,
}

pub mod vk {
    pub const SHIFT: [u16; 3] = [0x10, 0xA0, 0xA1];
    pub const CTRL: [u16; 3] = [0x11, 0xA2, 0xA3];
    pub const ALT: [u16; 3] = [0x12, 0xA4, 0xA5];
    pub const WIN: [u16; 2] = [0x5B, 0x5C];
}

pub fn is_modifier(code: u16) -> bool {
    vk::SHIFT.contains(&code) || vk::CTRL.contains(&code) || vk::ALT.contains(&code) || vk::WIN.contains(&code)
}

fn modifier_key(code: u16) -> Key {
    let (scan, extended) = match code {
        0xA0 | 0x10 => (0x2A, false),
        0xA1 => (0x36, false),
        0xA3 => (0x1D, true),
        _ => (0x1D, false),
    };
    Key { vk: code, scan, extended }
}

impl Engine {
    pub fn new(settings: Settings, local: Desktop) -> Self {
        Self {
            settings,
            local,
            layout: None,
            remote_mode: false,
            pos: (0.0, 0.0),
            monitor: 0,
            left_at: (0, 0),
            keys: [0; 256],
            buttons: [0; 5],
            locked: false,
            game: false,
            push_started: None,
            push_last: None,
        }
    }

    pub fn is_remote(&self) -> bool {
        self.remote_mode
    }

    /// Где держать локальный курсор, пока управляем вторым ПК.
    pub fn park(&self) -> (i32, i32) {
        self.local
            .primary()
            .map_or((0, 0), |m| (m.rect.x + m.rect.w / 2, m.rect.y + m.rect.h / 2))
    }

    pub fn set_settings(&mut self, settings: Settings) {
        self.settings = settings;
    }

    /// Новая раскладка (или `None`, если второй ПК отключился).
    pub fn set_layout(&mut self, local: Desktop, layout: Option<Layout>) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.remote_mode {
            match &layout {
                None => self.leave(None, &mut actions),
                Some(l) => {
                    let (x, y, m) = l.remote.nearest(self.pos.0, self.pos.1);
                    self.pos = (x, y);
                    self.monitor = m;
                }
            }
        }
        self.local = local;
        self.layout = layout;
        actions
    }

    /// Система забрала ввод (блокировка, UAC): отпускания клавиш мы не увидим.
    pub fn reset(&mut self) -> Vec<Action> {
        let mut actions = Vec::new();
        self.leave(None, &mut actions);
        self.keys = [0; 256];
        self.buttons = [0; 5];
        actions
    }

    pub fn toggle(&mut self, cursor: (i32, i32), probe: &dyn Probe) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.remote_mode {
            self.leave(None, &mut actions);
        } else if let Some(layout) = &self.layout {
            // Входим в центр основного экрана второго ПК.
            let Some(m) = layout.remote.primary() else { return actions };
            let target = ((m.rect.x + m.rect.w / 2) as f64, (m.rect.y + m.rect.h / 2) as f64);
            self.left_at = cursor;
            self.enter(target, probe, &mut actions);
        }
        actions
    }

    fn enter(&mut self, target: (f64, f64), probe: &dyn Probe, actions: &mut Vec<Action>) {
        let Some(layout) = &self.layout else { return };
        let (x, y, monitor) = layout.remote.nearest(target.0, target.1);
        self.pos = (x, y);
        self.monitor = monitor;
        self.remote_mode = true;
        self.push_started = None;
        actions.push(Action::Send(Ctl::Enter { x: x as i32, y: y as i32 }));
        // Зажатые Ctrl и Shift продолжают действовать и на втором ПК.
        for code in [0xA0, 0xA1, 0xA2, 0xA3] {
            if self.keys[code as usize] & LOCAL != 0 && probe.is_down(code) {
                self.keys[code as usize] |= REMOTE;
                actions.push(Action::Send(Ctl::Key { key: modifier_key(code), down: true }));
            }
        }
        actions.push(Action::Engaged(true));
        let park = self.park();
        actions.push(Action::Warp(park.0, park.1));
    }

    fn leave(&mut self, target: Option<(f64, f64)>, actions: &mut Vec<Action>) {
        if !self.remote_mode {
            return;
        }
        self.remote_mode = false;
        actions.push(Action::Send(Ctl::Leave));
        actions.push(Action::Engaged(false));
        let (x, y) = target.map_or(self.left_at, |(x, y)| (x as i32, y as i32));
        actions.push(Action::Warp(x, y));
        if std::mem::take(&mut self.game) {
            actions.push(Action::GameMode(false));
        }
    }

    fn button_held(&self) -> bool {
        self.buttons.iter().any(|b| *b != 0)
    }

    /// `cursor` — где курсор сейчас, `to` — куда его собирается сдвинуть система.
    pub fn mouse_move(&mut self, cursor: (i32, i32), to: (i32, i32), now: Instant, probe: &dyn Probe) -> Verdict {
        if self.remote_mode {
            return self.move_remote(cursor, to);
        }
        let mut verdict = Verdict::default();
        if self.local.at(to.0, to.1).is_some() || self.locked || self.button_held() {
            return verdict;
        }
        let Some(layout) = &self.layout else { return verdict };
        let (_, _, monitor) = self.local.nearest(cursor.0 as f64, cursor.1 as f64);
        let rect = self.local.monitors[monitor].rect;
        for side in exit_sides(rect, to.0 as f64, to.1 as f64) {
            let (along, low, high) = match side {
                Side::Left | Side::Right => (to.1, rect.y, rect.bottom() - 1),
                Side::Top | Side::Bottom => (to.0, rect.x, rect.right() - 1),
            };
            let along = along.clamp(low, high);
            let guard = self.settings.corner_guard.min((high - low) / 4);
            if along < low + guard || along > high - guard {
                continue;
            }
            let Some(target) = layout.to_remote(monitor, side, along as f64, self.settings.whole_edge) else {
                continue;
            };
            if !self.pushed_long_enough(now) || probe.is_blocked() {
                return verdict;
            }
            self.left_at = cursor;
            self.enter(target, probe, &mut verdict.actions);
            verdict.swallow = true;
            return verdict;
        }
        verdict
    }

    fn pushed_long_enough(&mut self, now: Instant) -> bool {
        if self.settings.switch_delay.is_zero() {
            return true;
        }
        let fresh = self.push_last.is_some_and(|t| now.duration_since(t) < PUSH_GAP);
        self.push_last = Some(now);
        let started = match self.push_started {
            Some(t) if fresh => t,
            _ => *self.push_started.insert(now),
        };
        now.duration_since(started) >= self.settings.switch_delay
    }

    fn move_remote(&mut self, cursor: (i32, i32), to: (i32, i32)) -> Verdict {
        let mut verdict = Verdict { swallow: true, ..Default::default() };
        let (dx, dy) = (to.0 - cursor.0, to.1 - cursor.1);
        let park = self.park();
        if (cursor.0 - park.0).abs() > DRIFT_LIMIT || (cursor.1 - park.1).abs() > DRIFT_LIMIT {
            verdict.actions.push(Action::Warp(park.0, park.1));
        }
        if dx == 0 && dy == 0 {
            return verdict;
        }
        if self.game {
            verdict.actions.push(Action::Send(Ctl::MoveRelative { dx, dy }));
            return verdict;
        }
        let held = self.button_held();
        let Some(layout) = &self.layout else { return verdict };
        // На экране с крупным масштабом курсор должен ехать так же быстро.
        let speed = self.settings.speed * layout.remote.primary_scale() / layout.local.primary_scale();
        let (x, y) = (self.pos.0 + dx as f64 * speed, self.pos.1 + dy as f64 * speed);

        if let Some(monitor) = layout.remote.at(x.floor() as i32, y.floor() as i32) {
            self.pos = (x, y);
            self.monitor = monitor;
        } else {
            let rect = layout.remote.monitors[self.monitor].rect;
            if !self.locked && !held {
                for side in exit_sides(rect, x, y) {
                    let (cx, cy) = rect.clamp(x, y);
                    let along = if matches!(side, Side::Left | Side::Right) { cy } else { cx };
                    if let Some(target) = layout.to_local(self.monitor, side, along, self.settings.whole_edge) {
                        self.leave(Some(target), &mut verdict.actions);
                        return verdict;
                    }
                }
            }
            let (x, y, monitor) = layout.remote.nearest(x, y);
            self.pos = (x, y);
            self.monitor = monitor;
        }
        verdict
            .actions
            .push(Action::Send(Ctl::Move { x: self.pos.0.floor() as i32, y: self.pos.1.floor() as i32 }));
        verdict
    }

    pub fn button(&mut self, button: Button, down: bool) -> Verdict {
        let slot = &mut self.buttons[button as usize];
        let owner = if down {
            *slot = if self.remote_mode { REMOTE } else { LOCAL };
            *slot
        } else {
            std::mem::take(slot)
        };
        // Отпускание без известного нажатия относится к активному экрану.
        let remote = owner == REMOTE || (owner == 0 && self.remote_mode);
        let mut verdict = Verdict { swallow: remote, ..Default::default() };
        if remote && self.remote_mode {
            verdict.actions.push(Action::Send(Ctl::Button { button, down }));
        }
        verdict
    }

    pub fn wheel(&mut self, horizontal: bool, delta: i32) -> Verdict {
        let mut verdict = Verdict { swallow: self.remote_mode, ..Default::default() };
        if self.remote_mode {
            verdict.actions.push(Action::Send(Ctl::Wheel { horizontal, delta }));
        }
        verdict
    }

    fn mods(&mut self, probe: &dyn Probe) -> Mods {
        let mut held = |codes: &[u16]| {
            codes.iter().any(|&code| {
                let slot = &mut self.keys[code as usize];
                // Пока ввод локальный, система сама знает точное состояние.
                if !self.remote_mode && *slot != 0 && !probe.is_down(code) {
                    *slot = 0;
                }
                *slot != 0
            })
        };
        Mods { ctrl: held(&vk::CTRL), alt: held(&vk::ALT), shift: held(&vk::SHIFT), win: held(&vk::WIN) }
    }

    pub fn key(&mut self, key: Key, down: bool, cursor: (i32, i32), probe: &dyn Probe) -> Verdict {
        let mut verdict = Verdict::default();
        let index = (key.vk & 0xFF) as usize;
        const HOTKEY: u8 = 4;

        if !down {
            let owner = std::mem::take(&mut self.keys[index]);
            if owner & HOTKEY != 0 {
                verdict.swallow = true;
                return verdict;
            }
            let remote = owner & REMOTE != 0 || (owner == 0 && self.remote_mode);
            if remote && self.remote_mode {
                verdict.actions.push(Action::Send(Ctl::Key { key, down }));
            }
            verdict.swallow = remote && owner & LOCAL == 0;
            return verdict;
        }

        if self.keys[index] & HOTKEY != 0 {
            verdict.swallow = true; // автоповтор горячей клавиши
            return verdict;
        }
        if self.keys[index] == 0 {
            if !is_modifier(key.vk) {
                let mods = self.mods(probe);
                let hk = &self.settings.hotkeys;
                let hit = |h: &crate::config::Hotkey| h.vk != 0 && h.vk == key.vk && h.mods == mods;
                let (toggle, files, lock, game, quit) =
                    (hit(&hk.toggle), hit(&hk.send_files), hit(&hk.lock), hit(&hk.game), hit(&hk.quit));
                if toggle || files || lock || game || quit {
                    self.keys[index] = HOTKEY;
                    verdict.swallow = true;
                    if toggle {
                        verdict.actions = self.toggle(cursor, probe);
                    } else if files {
                        verdict.actions.push(if self.remote_mode {
                            Action::Send(Ctl::SendClipboardFiles)
                        } else {
                            Action::SendFiles
                        });
                    } else if lock {
                        self.locked = !self.locked;
                        verdict.actions.push(Action::Locked(self.locked));
                    } else if game {
                        if self.remote_mode {
                            self.game = !self.game;
                            verdict.actions.push(Action::GameMode(self.game));
                        }
                    } else {
                        self.leave(None, &mut verdict.actions);
                        verdict.actions.push(Action::Quit);
                    }
                    return verdict;
                }
            }
            self.keys[index] = if self.remote_mode { REMOTE } else { LOCAL };
        }

        let owner = self.keys[index];
        if self.remote_mode {
            verdict.swallow = true;
            if owner & REMOTE != 0 {
                verdict.actions.push(Action::Send(Ctl::Key { key, down }));
            }
        } else {
            // Клавиша нажата ещё на втором ПК — её повторы здесь не нужны.
            verdict.swallow = owner & LOCAL == 0;
        }
        verdict
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::{Monitor, Rect};
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;

    #[derive(Default)]
    struct Fake {
        down: RefCell<HashSet<u16>>,
        blocked: Cell<bool>,
    }
    impl Probe for Fake {
        fn is_down(&self, vk: u16) -> bool {
            self.down.borrow().contains(&vk)
        }
        fn is_blocked(&self) -> bool {
            self.blocked.get()
        }
    }

    fn screen(w: i32, h: i32, scale: u32) -> Desktop {
        Desktop { monitors: vec![Monitor { rect: Rect::new(0, 0, w, h), scale, primary: true }] }
    }

    fn engine() -> (Engine, Fake) {
        let settings = Settings {
            speed: 1.0,
            switch_delay: Duration::ZERO,
            corner_guard: 20,
            whole_edge: true,
            hotkeys: Hotkeys::default(),
        };
        let local = screen(1920, 1080, 100);
        let mut e = Engine::new(settings, local.clone());
        e.set_layout(local.clone(), Some(Layout::new(local, screen(1920, 1080, 100), None)));
        (e, Fake::default())
    }

    fn k(vk: u16) -> Key {
        Key { vk, scan: 1, extended: false }
    }
    fn sent(v: &[Action]) -> Vec<Ctl> {
        v.iter().filter_map(|a| if let Action::Send(c) = a { Some(c.clone()) } else { None }).collect()
    }
    fn cross(e: &mut Engine, f: &Fake) -> Verdict {
        e.mouse_move((1919, 500), (1925, 500), Instant::now(), f)
    }

    #[test]
    fn crosses_and_returns() {
        let (mut e, f) = engine();
        assert!(!e.mouse_move((1000, 500), (1919, 500), Instant::now(), &f).swallow);
        let v = cross(&mut e, &f);
        assert!(v.swallow && e.is_remote());
        assert_eq!(sent(&v.actions), vec![Ctl::Enter { x: 0, y: 500 }]);
        assert!(v.actions.contains(&Action::Warp(960, 540)));
        let v = e.mouse_move((960, 540), (970, 545), Instant::now(), &f);
        assert_eq!(sent(&v.actions), vec![Ctl::Move { x: 10, y: 505 }]);
        let v = e.mouse_move((960, 540), (940, 540), Instant::now(), &f);
        assert!(!e.is_remote());
        assert_eq!(sent(&v.actions), vec![Ctl::Leave]);
        assert!(v.actions.contains(&Action::Warp(1919, 505)));
    }

    #[test]
    fn stays_inside_remote_screen() {
        let (mut e, f) = engine();
        cross(&mut e, &f);
        let v = e.mouse_move((960, 540), (9000, 9000), Instant::now(), &f);
        assert_eq!(sent(&v.actions), vec![Ctl::Move { x: 1919, y: 1079 }]);
        assert!(e.is_remote());
    }

    #[test]
    fn no_switch_when_it_would_hurt() {
        let (mut e, f) = engine();
        // угол экрана
        assert!(!e.mouse_move((1919, 5), (1930, 5), Instant::now(), &f).swallow);
        // перетаскивание
        e.button(Button::Left, true);
        assert!(!cross(&mut e, &f).swallow);
        e.button(Button::Left, false);
        // полноэкранная игра
        f.blocked.set(true);
        assert!(!cross(&mut e, &f).swallow);
        f.blocked.set(false);
        // закрепление на экране
        let lock = e.settings.hotkeys.lock;
        press_mods(&mut e, &f, lock.mods);
        assert!(e.key(k(lock.vk), true, (0, 0), &f).swallow);
        assert!(!cross(&mut e, &f).swallow);
    }

    fn press_mods(e: &mut Engine, f: &Fake, m: Mods) {
        for (on, code) in [(m.ctrl, 0xA2), (m.alt, 0xA4), (m.shift, 0xA0), (m.win, 0x5B)] {
            if on {
                e.key(k(code), true, (0, 0), f);
                f.down.borrow_mut().insert(code);
            }
        }
    }

    #[test]
    fn delay_requires_steady_push() {
        let (mut e, f) = engine();
        e.settings.switch_delay = Duration::from_millis(200);
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        let push = |e: &mut Engine, ms| e.mouse_move((1919, 500), (1925, 500), at(ms), &f).swallow;
        assert!(!push(&mut e, 0));
        assert!(!push(&mut e, 100));
        assert!(!push(&mut e, 900)); // пауза — отсчёт заново
        assert!(!push(&mut e, 1000));
        assert!(push(&mut e, 1101));
    }

    #[test]
    fn key_release_follows_its_press() {
        let (mut e, f) = engine();
        // 'A' нажата локально, отпущена уже на втором ПК: отпускание локальное.
        assert!(!e.key(k(0x41), true, (0, 0), &f).swallow);
        cross(&mut e, &f);
        assert!(e.key(k(0x41), true, (0, 0), &f).actions.is_empty()); // автоповтор
        let v = e.key(k(0x41), false, (0, 0), &f);
        assert!(!v.swallow && v.actions.is_empty());
        // 'B' нажата на втором ПК, отпущена после возврата: сюда не просочится.
        assert!(e.key(k(0x42), true, (0, 0), &f).swallow);
        e.mouse_move((960, 540), (900, 540), Instant::now(), &f);
        assert!(!e.is_remote());
        assert!(e.key(k(0x42), true, (0, 0), &f).swallow);
        assert!(e.key(k(0x42), false, (0, 0), &f).swallow);
        assert!(!e.key(k(0x42), true, (0, 0), &f).swallow);
    }

    #[test]
    fn held_ctrl_is_carried_over() {
        let (mut e, f) = engine();
        e.key(k(0xA2), true, (0, 0), &f);
        f.down.borrow_mut().insert(0xA2);
        let v = cross(&mut e, &f);
        assert!(matches!(sent(&v.actions)[1], Ctl::Key { key: Key { vk: 0xA2, .. }, down: true }));
        let v = e.key(k(0xA2), false, (0, 0), &f);
        assert!(!v.swallow, "локальная система тоже должна увидеть отпускание");
        assert_eq!(sent(&v.actions).len(), 1);
    }

    #[test]
    fn buttons_follow_their_press() {
        let (mut e, f) = engine();
        cross(&mut e, &f);
        assert!(e.button(Button::Right, true).swallow);
        e.toggle((0, 0), &f);
        let v = e.button(Button::Right, false);
        assert!(v.swallow && v.actions.is_empty());
    }

    #[test]
    fn hotkeys_and_game_mode() {
        let (mut e, f) = engine();
        let hk = e.settings.hotkeys.clone();
        let toggle = hk.toggle;
        press_mods(&mut e, &f, toggle.mods);
        assert!(e.key(k(toggle.vk), true, (0, 0), &f).swallow && e.is_remote());
        assert!(e.key(k(toggle.vk), true, (0, 0), &f).actions.is_empty(), "автоповтор не переключает обратно");
        assert!(e.key(k(toggle.vk), false, (0, 0), &f).swallow);
        e.game = true;
        let v = e.mouse_move((960, 540), (900, 540), Instant::now(), &f);
        assert_eq!(sent(&v.actions), vec![Ctl::MoveRelative { dx: -60, dy: 0 }]);
        let actions = e.toggle((0, 0), &f);
        assert!(actions.contains(&Action::GameMode(false)));
        e.toggle((77, 88), &f);
        assert!(e.toggle((960, 540), &f).contains(&Action::Warp(77, 88)), "курсор возвращается на своё место");
    }

    #[test]
    fn disconnect_returns_control() {
        let (mut e, f) = engine();
        cross(&mut e, &f);
        let a = e.set_layout(screen(1920, 1080, 100), None);
        assert!(!e.is_remote() && a.contains(&Action::Engaged(false)));
        assert!(!cross(&mut e, &f).swallow);
    }

    #[test]
    fn speed_accounts_for_dpi() {
        let (mut e, f) = engine();
        let local = screen(1920, 1080, 100);
        e.set_layout(local.clone(), Some(Layout::new(local, screen(3840, 2160, 200), None)));
        cross(&mut e, &f);
        let v = e.mouse_move((960, 540), (970, 540), Instant::now(), &f);
        assert!(matches!(sent(&v.actions)[0], Ctl::Move { x: 20, .. }));
    }
}
