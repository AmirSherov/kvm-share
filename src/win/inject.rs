//! Воспроизведение ввода на управляемом ПК.

use std::collections::HashSet;
use std::sync::Mutex;

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::proto::{Button, Ctl, Key};

#[derive(Default)]
struct Held {
    keys: HashSet<Key>,
    buttons: HashSet<u8>,
    mouse_keys: Option<MOUSEKEYS>,
}

pub struct Injector {
    held: Mutex<Held>,
    dry_run: bool,
}

const SIZE: i32 = size_of::<INPUT>() as i32;

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

/// Координата в шкалу 0..65535 с округлением вверх: Windows при обратном
/// пересчёте отбрасывает дробь и попадает ровно в нужный пиксель.
pub fn normalize(value: i32, origin: i32, size: i32) -> i32 {
    let size = size.max(1) as i64;
    (((value - origin) as i64 * 65536 + size - 1) / size).clamp(0, 65535) as i32
}

fn move_to(x: i32, y: i32) {
    unsafe {
        let nx = normalize(x, GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_CXVIRTUALSCREEN));
        let ny = normalize(y, GetSystemMetrics(SM_YVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
        SendInput(&[mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, nx, ny, 0)], SIZE);
        let mut p = POINT::default();
        if GetCursorPos(&mut p).is_ok() && (p.x, p.y) != (x, y) {
            let _ = SetCursorPos(x, y);
        }
    }
}

fn button(button: Button, down: bool) {
    // SendInput работает с физическими кнопками, а к нам пришли логические.
    let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
    let button = match button {
        Button::Left if swapped => Button::Right,
        Button::Right if swapped => Button::Left,
        b => b,
    };
    let (press, release, data) = match button {
        Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        Button::X1 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
        Button::X2 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
    };
    unsafe { SendInput(&[mouse(if down { press } else { release }, 0, 0, data)], SIZE) };
}

/// Клавиши, у которых скан-код отсутствует или неоднозначен.
fn needs_vk(key: &Key) -> bool {
    key.scan == 0 || matches!(key.vk, 0x13 | 0x90 | 0xA6..=0xB7)
}

fn key(key: &Key, down: bool) {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    if key.extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    let by_vk = needs_vk(key);
    if !by_vk {
        flags |= KEYEVENTF_SCANCODE;
    }
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(if by_vk { key.vk } else { 0 }),
                wScan: key.scan & 0xFF,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe { SendInput(&[input], SIZE) };
}

impl Injector {
    pub fn new(dry_run: bool) -> Self {
        Self { held: Mutex::default(), dry_run }
    }

    pub fn apply(&self, message: &Ctl) {
        if self.dry_run {
            if !matches!(message, Ctl::Key { .. }) {
                log::info!("ввод: {message:?}");
            }
            return;
        }
        let mut held = self.held.lock().unwrap();
        match message {
            Ctl::Enter { x, y } => {
                show_cursor_without_mouse(&mut held);
                move_to(*x, *y);
            }
            Ctl::Move { x, y } => move_to(*x, *y),
            Ctl::MoveRelative { dx, dy } => unsafe {
                SendInput(&[mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_MOVE_NOCOALESCE, *dx, *dy, 0)], SIZE);
            },
            Ctl::Button { button: b, down } => {
                // «Пустое» отпускание правой кнопки Windows считает кликом.
                let known = if *down { held.buttons.insert(*b as u8) } else { held.buttons.remove(&(*b as u8)) };
                if known {
                    button(*b, *down);
                }
            }
            Ctl::Wheel { horizontal, delta } => unsafe {
                let flag = if *horizontal { MOUSEEVENTF_HWHEEL } else { MOUSEEVENTF_WHEEL };
                SendInput(&[mouse(flag, 0, 0, *delta)], SIZE);
            },
            Ctl::Key { key: k, down } => {
                if *down {
                    held.keys.insert(*k);
                    key(k, true);
                } else if held.keys.remove(k) {
                    key(k, false);
                }
            }
            Ctl::Leave => release(&mut held),
            _ => {}
        }
    }
}

/// Отпустить всё, что осталось зажатым, и вернуть системные настройки.
fn release(held: &mut Held) {
    for k in held.keys.drain() {
        key(&k, false);
    }
    for b in held.buttons.drain() {
        button(Button::ALL[b as usize], false);
    }
    if let Some(mut old) = held.mouse_keys.take() {
        set_mouse_keys(&mut old);
    }
}

/// Без подключённой мыши Windows прячет курсор. «Мышь с клавиатуры»
/// заставляет её показать курсор; настройка временная и возвращается назад.
fn show_cursor_without_mouse(held: &mut Held) {
    unsafe {
        if GetSystemMetrics(SM_MOUSEPRESENT) != 0 || held.mouse_keys.is_some() {
            return;
        }
        let mut old = MOUSEKEYS { cbSize: size_of::<MOUSEKEYS>() as u32, ..Default::default() };
        let read = SystemParametersInfoW(
            SPI_GETMOUSEKEYS,
            old.cbSize,
            Some(&mut old as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        if read.is_ok() {
            const AVAILABLE: u32 = 2;
            const ON: u32 = 1;
            let mut new = old;
            new.dwFlags = AVAILABLE | ON;
            set_mouse_keys(&mut new);
            held.mouse_keys = Some(old);
        }
    }
}

use windows::Win32::UI::Accessibility::MOUSEKEYS;

fn set_mouse_keys(value: &mut MOUSEKEYS) {
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_SETMOUSEKEYS,
            value.cbSize,
            Some(value as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
}

#[cfg(test)]
mod tests {
    use super::normalize;

    #[test]
    fn every_pixel_is_reachable() {
        for (origin, size) in [(0, 1920), (-1920, 5760), (-1080, 7680), (0, 1366)] {
            for x in origin..origin + size {
                let n = normalize(x, origin, size) as i64;
                assert_eq!((n * size as i64 / 65536) as i32 + origin, x);
            }
        }
    }
}
