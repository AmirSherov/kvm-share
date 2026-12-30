//! Всё, что связано с Windows.

pub mod capture;
pub mod clipboard;
pub mod codec;
pub mod display;
pub mod driver;
pub mod dropzone;
pub mod files;
pub mod gpu;
pub mod inject;
pub mod input;
pub mod monitor;
pub mod system;
pub mod tray;
pub mod viewer;

use std::sync::Arc;

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCWSTR};

use crate::config::Role;
use crate::geometry::{Desktop, Monitor, Rect};
use crate::hub::{Hub, Platform};
use crate::proto::{ClipItem, Ctl};
use crate::transport::Secure;

pub fn module() -> HINSTANCE {
    unsafe { GetModuleHandleW(None) }.map(|m| HINSTANCE(m.0)).unwrap_or_default()
}

/// Служебное окно без рамки. Процедура окна хранит состояние в thread_local.
pub fn create_window(class: &str, proc: WNDPROC, ex_style: WINDOW_EX_STYLE) -> windows::core::Result<HWND> {
    let name = HSTRING::from(class);
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: proc,
            hInstance: module(),
            lpszClassName: PCWSTR(name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc); // повторная регистрация безвредна
        CreateWindowExW(ex_style, &name, &name, WS_POPUP, 0, 0, 0, 0, None, None, Some(module()), None)
    }
}

pub fn message_loop() {
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Окно, которому можно слать сообщения из любого потока.
#[derive(Clone, Copy)]
pub struct Target(isize);

impl Target {
    pub fn new(hwnd: HWND) -> Self {
        Self(hwnd.0 as isize)
    }
    pub fn hwnd(self) -> HWND {
        HWND(self.0 as *mut _)
    }
    pub fn post(self, message: u32) {
        let _ = unsafe { PostMessageW(Some(self.hwnd()), message, WPARAM(0), LPARAM(0)) };
    }
}

pub fn screens() -> Desktop {
    unsafe extern "system" fn add(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let list = unsafe { &mut *(data.0 as *mut Vec<Monitor>) };
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            let r = info.rcMonitor;
            let (mut dpi, mut dpi_y) = (96, 96);
            let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y) };
            list.push(Monitor {
                rect: Rect::new(r.left, r.top, r.right - r.left, r.bottom - r.top),
                scale: (dpi * 100 + 48) / 96,
                primary: info.dwFlags & 1 != 0,
            });
        }
        true.into()
    }
    let mut monitors: Vec<Monitor> = Vec::new();
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(add), LPARAM(&mut monitors as *mut _ as isize)) };
    monitors.sort_by_key(|m| (!m.primary, m.rect.x, m.rect.y));
    Desktop { monitors }
}

/// Настоящая система. Каждый компонент живёт в своём потоке.
pub struct Windows {
    input: input::InputThread,
    injector: inject::Injector,
    clipboard: clipboard::ClipboardThread,
    drop: dropzone::DropThread,
    tray: Option<tray::Tray>,
    /// Отладка двух копий на одном ПК.
    debug: bool,
}

impl Windows {
    pub fn start(hub: &Arc<Hub>, with_tray: bool) -> Self {
        Self {
            input: input::InputThread::start(hub.clone()),
            injector: inject::Injector::new(false),
            clipboard: clipboard::ClipboardThread::start(hub.clone()),
            drop: dropzone::DropThread::start(hub.clone()),
            tray: with_tray.then(|| tray::Tray::start(hub.clone())),
            debug: false,
        }
    }

    /// Не выполнять ввод, а только писать его в журнал — для отладки двух
    /// копий программы на одном ПК.
    pub fn log_input_only(mut self) -> Self {
        self.injector = inject::Injector::new(true);
        self.debug = true;
        self
    }
}

impl Platform for Windows {
    fn screens(&self) -> Desktop {
        screens()
    }
    fn input(&self, message: &Ctl) {
        self.injector.apply(message);
    }
    fn refresh(&self) {
        self.input.refresh();
        if let Some(t) = &self.tray {
            t.refresh();
        }
    }
    fn clipboard(&self, items: Vec<ClipItem>) {
        self.clipboard.put(clipboard::Incoming::Items(items));
    }
    fn clipboard_files(&self, offer: u64) {
        self.clipboard.put(clipboard::Incoming::Files(offer));
    }
    fn send_clipboard_files(&self) {
        self.clipboard.put(clipboard::Incoming::SendFiles);
    }
    fn drop_zones(&self, zones: Vec<Rect>) {
        self.drop.set_zones(zones);
    }
    fn lock_screen(&self) {
        system::lock_screen();
    }
    fn notify(&self, title: &str, text: &str) {
        if let Some(t) = &self.tray {
            t.notify(title, text);
        }
    }
    fn video(&self, hub: &Arc<Hub>, secure: Secure) {
        if hub.config().role == Some(Role::Main) {
            capture::run(hub, secure);
        } else {
            viewer::run(hub, secure, self.debug);
        }
    }
    fn remove_monitor(&self) {
        display::close();
    }
}
