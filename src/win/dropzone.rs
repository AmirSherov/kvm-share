//! Отправка перетаскиванием: тащим файлы к краю экрана, за которым стоит
//! второй ПК, — появляется зона, куда их можно бросить.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::Shell::HDROP;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Ref, Result, implement, w};

use super::clipboard::dropped_files;
use super::{Target, create_window, message_loop};
use crate::geometry::Rect;
use crate::hub::Hub;
use crate::transfer;

const TIMER: usize = 1;
const IDLE_MS: u32 = 120;
const ACTIVE_MS: u32 = 30;
const SIZE: (i32, i32) = (300, 120);
const BACK: COLORREF = COLORREF(0x001F140F);
const ACCENT: COLORREF = COLORREF(0x0024B2FF);
const TEXT: COLORREF = COLORREF(0x00F7EEE9);

struct State {
    hub: Arc<Hub>,
    zones: Arc<Mutex<Vec<Rect>>>,
    visible: Cell<bool>,
    hovered: Cell<bool>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

pub struct DropThread {
    zones: Arc<Mutex<Vec<Rect>>>,
}

impl DropThread {
    pub fn start(hub: Arc<Hub>) -> Self {
        let zones = Arc::new(Mutex::new(Vec::new()));
        let shared = zones.clone();
        let (tx, ready): (Sender<Target>, _) = mpsc::channel();
        thread::spawn(move || unsafe {
            let _ = OleInitialize(None);
            let style = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
            let window = create_window("KvmShareDrop", Some(window_proc), style).expect("окно перетаскивания");
            STATE.set(Some(State { hub: hub.clone(), zones: shared, visible: Cell::new(false), hovered: Cell::new(false) }));
            let target: IDropTarget = Zone { hub, window: Target::new(window), files: AtomicBool::new(false) }.into();
            if let Err(e) = RegisterDragDrop(window, &target) {
                log::warn!("перетаскивание к краю недоступно: {e}");
            }
            SetTimer(Some(window), TIMER, IDLE_MS, None);
            let _ = tx.send(Target::new(window));
            message_loop();
        });
        let _ = ready.recv();
        Self { zones }
    }

    pub fn set_zones(&self, zones: Vec<Rect>) {
        *self.zones.lock().unwrap() = zones;
    }
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match message {
        WM_TIMER => {
            tick(window);
            LRESULT(0)
        }
        WM_PAINT => {
            paint(window);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, w, l) },
    }
}

/// Пока зажата левая кнопка у нужного края, держим под курсором окно-приёмник.
/// Оно почти невидимо и проявляется, только если действительно тащат файлы:
/// при выделении текста или переносе окон мышь захвачена и сюда не попадает.
fn tick(window: HWND) {
    STATE.with_borrow(|s| {
        let Some(s) = s else { return };
        let pressed = unsafe { GetAsyncKeyState(1) } as u16 & 0x8000 != 0;
        let zones = s.zones.lock().unwrap();
        let mut p = POINT::default();
        let zone = (pressed && !zones.is_empty() && unsafe { GetCursorPos(&mut p) }.is_ok())
            .then(|| zones.iter().find(|z| z.contains(p.x, p.y)).copied())
            .flatten()
            .filter(|_| s.hub.config().edge_drop);
        match zone {
            Some(z) if !s.visible.get() => show(s, window, z, p),
            None if s.visible.get() && !(pressed && s.hovered.get()) => hide(s, window),
            _ => {}
        }
        unsafe { SetTimer(Some(window), TIMER, if pressed { ACTIVE_MS } else { IDLE_MS }, None) };
    });
}

fn show(s: &State, window: HWND, zone: Rect, p: POINT) {
    unsafe {
        let monitor = MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let m = info.rcMonitor;
        // Сначала ставим окно на нужный монитор, чтобы узнать его масштаб.
        let _ = SetWindowPos(window, Some(HWND_TOPMOST), p.x, p.y, 1, 1, SWP_NOACTIVATE);
        let dpi = GetDpiForWindow(window).max(96) as i32;
        let (w, h) = (SIZE.0 * dpi / 96, SIZE.1 * dpi / 96);
        let x = (p.x - w / 2).clamp(m.left, (m.right - w).max(m.left));
        let y = (p.y - h / 2).clamp(m.top, (m.bottom - h).max(m.top));
        let (x, y) = if zone.w < zone.h {
            (if zone.x == m.left { m.left } else { m.right - w }, y)
        } else {
            (x, if zone.y == m.top { m.top } else { m.bottom - h })
        };
        let _ = SetLayeredWindowAttributes(window, COLORREF(0), 1, LWA_ALPHA);
        let _ = SetWindowPos(window, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        s.visible.set(true);
    }
}

fn hide(s: &State, window: HWND) {
    let _ = unsafe { ShowWindow(window, SW_HIDE) };
    s.visible.set(false);
    s.hovered.set(false);
}

fn paint(window: HWND) {
    let name = STATE.with_borrow(|s| s.as_ref().map(|s| s.hub.peek().peer_name.clone())).unwrap_or_default();
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(window, &mut ps);
        let mut rect = RECT::default();
        let _ = GetClientRect(window, &mut rect);
        let dpi = GetDpiForWindow(window).max(96) as i32;
        let back = CreateSolidBrush(BACK);
        let accent = CreateSolidBrush(ACCENT);
        FillRect(dc, &rect, accent);
        let border = 3 * dpi / 96;
        let inner = RECT { left: rect.left + border, top: rect.top + border, right: rect.right - border, bottom: rect.bottom - border };
        FillRect(dc, &inner, back);
        SetBkMode(dc, TRANSPARENT);
        let font = |size: i32, weight: i32| {
            CreateFontW(-size * dpi / 96, 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"))
        };
        let (big, small) = (font(18, 600), font(14, 400));
        let half = (rect.top + rect.bottom) / 2;
        let line = |text: &str, font: HFONT, color: COLORREF, top: i32, bottom: i32| {
            let old = SelectObject(dc, font.into());
            SetTextColor(dc, color);
            let mut area = RECT { left: inner.left + 8, top, right: inner.right - 8, bottom };
            let mut text: Vec<u16> = text.encode_utf16().collect();
            DrawTextW(dc, &mut text, &mut area, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
            SelectObject(dc, old);
        };
        line("Отпустите, чтобы отправить", big, TEXT, inner.top + 16 * dpi / 96, half + 2);
        line(&format!("на «{name}»"), small, ACCENT, half + 2, inner.bottom - 16 * dpi / 96);
        for object in [HGDIOBJ::from(back), accent.into(), big.into(), small.into()] {
            let _ = DeleteObject(object);
        }
        let _ = EndPaint(window, &ps);
    }
}

#[implement(IDropTarget)]
struct Zone {
    hub: Arc<Hub>,
    window: Target,
    files: AtomicBool,
}

fn paths(data: &IDataObject) -> Vec<PathBuf> {
    let format = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    unsafe {
        let Ok(mut medium) = data.GetData(&format) else { return Vec::new() };
        let list = dropped_files(HDROP(medium.u.hGlobal.0));
        ReleaseStgMedium(&mut medium);
        list
    }
}

impl Zone {
    fn hover(&self, on: bool) {
        self.files.store(on, Ordering::Relaxed);
        STATE.with_borrow(|s| {
            if let Some(s) = s {
                s.hovered.set(on);
            }
        });
        unsafe {
            let _ = SetLayeredWindowAttributes(self.window.hwnd(), COLORREF(0), if on { 238 } else { 1 }, LWA_ALPHA);
            let _ = InvalidateRect(Some(self.window.hwnd()), None, true);
        }
    }
    fn effect(&self, out: *mut DROPEFFECT) {
        if let Some(out) = unsafe { out.as_mut() } {
            *out = if self.files.load(Ordering::Relaxed) { DROPEFFECT_COPY } else { DROPEFFECT_NONE };
        }
    }
}

impl IDropTarget_Impl for Zone_Impl {
    fn DragEnter(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        self.hover(data.ok().is_ok_and(|d| !paths(d).is_empty()));
        self.effect(effect);
        Ok(())
    }
    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        self.effect(effect);
        Ok(())
    }
    fn DragLeave(&self) -> Result<()> {
        self.hover(false);
        Ok(())
    }
    fn Drop(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let list = data.ok().map(paths).unwrap_or_default();
        self.effect(effect);
        self.hover(false);
        STATE.with_borrow(|s| {
            if let Some(s) = s {
                hide(s, self.window.hwnd());
            }
        });
        let hub = self.hub.clone();
        thread::spawn(move || transfer::push(&hub, list));
        Ok(())
    }
}
