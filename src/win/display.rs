//! Виртуальный монитор глазами Windows: найти, включить, подвинуть, выключить.
//! Права администратора здесь не нужны.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::POINTL;
use windows::Win32::Graphics::Gdi::*;
use windows::core::{HSTRING, PCWSTR};

use crate::geometry::Rect;

/// Столько умеет H.264 у всех видеокарт.
const LIMIT: u32 = 4096;

#[derive(Clone, Debug, PartialEq)]
pub struct Virtual {
    /// Имя вида `\\.\DISPLAY5`.
    pub name: String,
    pub attached: bool,
}

fn text(buffer: &[u16]) -> String {
    String::from_utf16_lossy(&buffer[..buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len())])
}

/// `None` — драйвер не установлен.
pub fn find() -> Option<Virtual> {
    let mut found: Option<Virtual> = None;
    for i in 0.. {
        let mut d = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
        if !unsafe { EnumDisplayDevicesW(None, i, &mut d, 0) }.as_bool() {
            break;
        }
        if !text(&d.DeviceID).to_lowercase().contains("mttvdd") && text(&d.DeviceString) != "Virtual Display Driver" {
            continue;
        }
        let v = Virtual { name: text(&d.DeviceName), attached: d.StateFlags.contains(DISPLAY_DEVICE_ATTACHED_TO_DESKTOP) };
        if v.attached {
            return Some(v);
        }
        found.get_or_insert(v);
    }
    found
}

fn devmode() -> DEVMODEW {
    DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() }
}

fn modes(name: &str) -> Vec<(u32, u32)> {
    let name = HSTRING::from(name);
    let mut list = Vec::new();
    for i in 0.. {
        let mut m = devmode();
        if !unsafe { EnumDisplaySettingsExW(&name, ENUM_DISPLAY_SETTINGS_MODE(i), &mut m, EDS_RAWMODE) }.as_bool() {
            break;
        }
        let size = (m.dmPelsWidth, m.dmPelsHeight);
        if !list.contains(&size) {
            list.push(size);
        }
    }
    list
}

/// Режим под экран второго ПК: точный, а если такого нет — ближайший по форме
/// и не крупнее самого экрана.
pub fn best_mode(name: &str, want: (u32, u32)) -> Option<(u32, u32)> {
    choose(&modes(name), want)
}

fn choose(modes: &[(u32, u32)], want: (u32, u32)) -> Option<(u32, u32)> {
    let usable = |m: &&(u32, u32)| m.0 <= LIMIT && m.1 <= LIMIT && m.0.is_multiple_of(2) && m.1.is_multiple_of(2);
    let shape = |m: &(u32, u32)| (m.0 as f64 / m.1 as f64).ln();
    let cost = |m: &(u32, u32)| {
        let bigger = m.0 > want.0 || m.1 > want.1;
        let area = m.0 as f64 * m.1 as f64 / (want.0 as f64 * want.1 as f64);
        (shape(m) - shape(&want)).abs() * 4.0 + area.ln().abs() + if bigger { 2.0 } else { 0.0 }
    };
    modes.iter().filter(usable).min_by(|a, b| cost(a).total_cmp(&cost(b))).copied()
}

/// Место и размер включённого монитора.
pub fn rect(name: &str) -> Option<Rect> {
    let mut m = devmode();
    if !unsafe { EnumDisplaySettingsExW(&HSTRING::from(name), ENUM_CURRENT_SETTINGS, &mut m, Default::default()) }.as_bool() {
        return None;
    }
    let p = unsafe { m.Anonymous1.Anonymous2.dmPosition };
    (m.dmPelsWidth > 0).then(|| Rect::new(p.x, p.y, m.dmPelsWidth as i32, m.dmPelsHeight as i32))
}

fn change(name: &str, mode: &DEVMODEW) -> Result<(), String> {
    unsafe {
        let staged = ChangeDisplaySettingsExW(&HSTRING::from(name), Some(mode), None, CDS_UPDATEREGISTRY | CDS_NORESET, None);
        if staged != DISP_CHANGE_SUCCESSFUL {
            return Err(format!("Windows не приняла режим экрана (код {})", staged.0));
        }
        let applied = ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None);
        if applied != DISP_CHANGE_SUCCESSFUL {
            return Err(format!("Windows не применила режим экрана (код {})", applied.0));
        }
    }
    Ok(())
}

/// Имя монитора, который включили мы. Чужой виртуальный монитор не выключаем.
static ACTIVE: Mutex<Option<String>> = Mutex::new(None);
/// Программа закрывается: включать монитор больше нельзя.
static CLOSING: AtomicBool = AtomicBool::new(false);

pub fn active() -> Option<String> {
    ACTIVE.lock().unwrap().clone()
}

pub fn attach(name: &str, place: Rect) -> Result<(), String> {
    let mut active = ACTIVE.lock().unwrap();
    if CLOSING.load(Ordering::SeqCst) {
        return Err("программа закрывается".into());
    }
    let mut m = devmode();
    m.dmFields = DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY;
    m.Anonymous1.Anonymous2.dmPosition = POINTL { x: place.x, y: place.y };
    (m.dmPelsWidth, m.dmPelsHeight) = (place.w as u32, place.h as u32);
    (m.dmBitsPerPel, m.dmDisplayFrequency) = (32, 60);
    change(name, &m)?;
    *active = Some(name.to_string());
    Ok(())
}

/// Передвинуть монитор, не меняя разрешения.
pub fn move_to(x: i32, y: i32) -> Result<(), String> {
    let Some(name) = active() else { return Ok(()) };
    let mut m = devmode();
    m.dmFields = DM_POSITION;
    m.Anonymous1.Anonymous2.dmPosition = POINTL { x, y };
    change(&name, &m)
}

fn detach_name(name: &str) {
    let mut m = devmode();
    m.dmFields = DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT; // нулевой размер выключает монитор
    if let Err(e) = change(name, &m) {
        log::warn!("виртуальный монитор не выключился: {e}");
    }
}

/// Выключить монитор, если его включили мы. Окна с него Windows перенесёт сама.
pub fn detach() {
    if let Some(name) = ACTIVE.lock().unwrap().take() {
        detach_name(&name);
    }
}

/// Выключить монитор насовсем: программа закрывается.
pub fn close() {
    CLOSING.store(true, Ordering::SeqCst);
    detach();
}

/// Монитор мог остаться включённым после сбоя или перезагрузки.
pub fn detach_leftover() {
    if let Some(v) = find().filter(|v| v.attached && super::driver::is_ours()) {
        detach_name(&v.name);
    }
}

#[cfg(test)]
mod tests {
    use super::choose;

    #[test]
    fn mode_fits_the_other_screen() {
        let modes = [(1280, 720), (1920, 1080), (1920, 1200), (2560, 1440), (2880, 1800), (3840, 2160), (7680, 4320), (1080, 1920)];
        assert_eq!(choose(&modes, (1920, 1080)), Some((1920, 1080)));
        assert_eq!(choose(&modes, (1080, 1920)), Some((1080, 1920)));
        // Точного режима нет: та же форма, не больше экрана.
        assert_eq!(choose(&modes, (3000, 1875)), Some((2880, 1800)));
        assert_eq!(choose(&modes, (7680, 4320)), Some((3840, 2160)), "больше кодек не умеет");
        assert_eq!(choose(&[], (1920, 1080)), None);
    }
}
