//! Значок в трее, его меню и всплывающие уведомления.

use std::cell::RefCell;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use windows::Win32::Foundation::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use super::{Target, create_window, input, message_loop, system};
use crate::config::{Mode, Role};
use crate::hub::Hub;

const WM_TRAY: u32 = WM_APP + 1;
const WM_NOTE: u32 = WM_APP + 2;
const WM_REFRESH: u32 = WM_APP + 3;
const ID: u32 = 1;

const OPEN: usize = 1;
const TOGGLE: usize = 2;
const SEND: usize = 3;
const FOLDER: usize = 4;
const QUIT: usize = 5;
const MONITOR: usize = 6;

static WINDOW: AtomicIsize = AtomicIsize::new(0);

struct State {
    hub: Arc<Hub>,
    notes: Receiver<(String, String)>,
    taskbar_created: u32,
    tip: String,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

pub struct Tray {
    window: Target,
    notes: Mutex<Sender<(String, String)>>,
}

impl Tray {
    pub fn start(hub: Arc<Hub>) -> Self {
        let (notes_tx, notes) = mpsc::channel();
        let (tx, ready) = mpsc::channel();
        thread::spawn(move || {
            let window = create_window("KvmShareTray", Some(window_proc), WINDOW_EX_STYLE(0)).expect("окно трея");
            // Проводник мог перезапуститься — тогда значок нужно добавить снова.
            let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
            STATE.set(Some(State { hub, notes, taskbar_created, tip: String::new() }));
            WINDOW.store(window.0 as isize, Ordering::SeqCst);
            add(window);
            let _ = tx.send(Target::new(window));
            message_loop();
        });
        Self { window: ready.recv().expect("трей не запустился"), notes: Mutex::new(notes_tx) }
    }

    pub fn notify(&self, title: &str, text: &str) {
        let _ = self.notes.lock().unwrap().send((title.into(), text.into()));
        self.window.post(WM_NOTE);
    }
    pub fn refresh(&self) {
        self.window.post(WM_REFRESH);
    }
}

fn data(window: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: window, uID: ID, ..Default::default() }
}

fn copy(to: &mut [u16], text: &str) {
    let limit = to.len() - 1;
    for (slot, c) in to[..limit].iter_mut().zip(text.encode_utf16()) {
        *slot = c;
    }
}

fn add(window: HWND) {
    unsafe {
        let mut d = data(window);
        d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        d.uCallbackMessage = WM_TRAY;
        let size = GetSystemMetrics(SM_CXSMICON);
        d.hIcon = LoadImageW(Some(super::module()), PCWSTR(std::ptr::without_provenance(1)), IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
            .map(|h| HICON(h.0))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default();
        copy(&mut d.szTip, "KVM Share");
        let _ = Shell_NotifyIconW(NIM_ADD, &d);
    }
}

pub fn remove() {
    let raw = WINDOW.load(Ordering::SeqCst);
    if raw != 0 {
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data(HWND(raw as *mut _))) };
    }
}

fn hub() -> Option<Arc<Hub>> {
    STATE.with_borrow(|s| s.as_ref().map(|s| s.hub.clone()))
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match message {
        WM_TRAY => match l.0 as u32 {
            WM_LBUTTONUP | NIN_BALLOONUSERCLICK => system::show_main_window(),
            WM_RBUTTONUP => menu(window),
            _ => {}
        },
        WM_NOTE => {
            // Показываем только последнее: Windows всё равно держит одно.
            let note = STATE.with_borrow(|s| s.as_ref().and_then(|s| s.notes.try_iter().last()));
            if let Some((title, text)) = note {
                let mut d = data(window);
                d.uFlags = NIF_INFO;
                d.dwInfoFlags = NIIF_NONE | NIIF_NOSOUND;
                copy(&mut d.szInfoTitle, &title);
                copy(&mut d.szInfo, &text);
                let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) };
            }
        }
        WM_REFRESH => update_tip(window),
        m if m != 0 && STATE.with(|s| s.try_borrow().is_ok_and(|s| s.as_ref().is_some_and(|s| s.taskbar_created == m))) => {
            add(window);
        }
        _ => return unsafe { DefWindowProcW(window, message, w, l) },
    }
    LRESULT(0)
}

fn update_tip(window: HWND) {
    let changed = STATE.with_borrow_mut(|s| {
        let s = s.as_mut()?;
        let tip = if s.hub.is_connected() {
            format!("KVM Share — на связи: {}", s.hub.peek().peer_name)
        } else {
            "KVM Share — нет связи".to_string()
        };
        (tip != s.tip).then(|| {
            s.tip = tip.clone();
            tip
        })
    });
    if let Some(tip) = changed {
        let mut d = data(window);
        d.uFlags = NIF_TIP;
        copy(&mut d.szTip, &tip);
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) };
    }
}

fn menu(window: HWND) {
    let Some(hub) = hub() else { return };
    let connected = hub.is_connected();
    let config = hub.config();
    let main = config.role == Some(Role::Main);
    let monitor = if main { config.mode == Mode::Monitor } else { hub.peek().monitor.showing };
    let choice = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let item = |id: usize, text: &str, enabled: bool| {
            let flags = if enabled { MF_STRING } else { MF_STRING | MF_GRAYED };
            let _ = AppendMenuW(menu, flags, id, &HSTRING::from(text));
        };
        item(OPEN, "Открыть KVM Share", true);
        let _ = SetMenuDefaultItem(menu, OPEN as u32, 0);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        if main {
            item(TOGGLE, "Переключить управление", connected && !monitor);
        }
        item(MONITOR, if main { "Второй ПК как монитор" } else { "Этот ПК как монитор" }, connected || monitor);
        if monitor {
            CheckMenuItem(menu, MONITOR as u32, MF_CHECKED.0);
        }
        item(SEND, "Отправить скопированные файлы", connected);
        item(FOLDER, "Папка с полученными файлами", true);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        item(QUIT, "Выход", true);
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        // Без этого меню не закроется по щелчку мимо него.
        let _ = SetForegroundWindow(window);
        let choice = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, p.x, p.y, None, window, None);
        let _ = DestroyMenu(menu);
        choice.0 as usize
    };
    match choice {
        OPEN => system::show_main_window(),
        TOGGLE => input::request_toggle(),
        // Перестройка экранов занимает время, а меню держит поток значка.
        MONITOR => {
            thread::spawn(move || hub.toggle_mode());
        }
        SEND => {
            if let Some(p) = hub.platform() {
                p.send_clipboard_files();
            }
        }
        FOLDER => {
            let dir = hub.config().downloads();
            let _ = std::fs::create_dir_all(&dir);
            system::open_path(&dir);
        }
        QUIT => system::quit(&hub),
        _ => {}
    }
}
