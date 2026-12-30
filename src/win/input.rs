//! Перехват мыши и клавиатуры на главном ПК.
//!
//! Хуки живут в отдельном потоке с повышенным приоритетом: Windows ждёт
//! ответа хука на каждое движение мыши, поэтому здесь ничего не блокируется —
//! сообщения уходят в очередь, медленная работа отдаётся другому потоку.

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
use windows::Win32::System::RemoteDesktop::{NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use super::{Target, create_window, message_loop};
use crate::config::{Config, Hotkey, Mode, Role};
use crate::engine::{Action, Engine, Probe, Settings, Verdict};
use crate::hub::Hub;
use crate::proto::{Button, Ctl, Key};
use crate::transfer;

const WM_REFRESH: u32 = WM_APP + 1;
const WM_TOGGLE: u32 = WM_APP + 2;
const TIMER_WATCHDOG: usize = 1;
const TIMER_SCREENS: usize = 2;
const HOTKEY_SEND: i32 = 1;
const HOTKEY_MONITOR: i32 = 2;
/// Размер невидимого окна под «припаркованным» курсором.
const CLOAK: i32 = 8;
/// Столько мс ввода мимо хука означает, что Windows его отключила.
const HOOK_LOST_MS: u32 = 1500;

type Job = Box<dyn FnOnce(&Arc<Hub>) + Send>;

struct State {
    hub: Arc<Hub>,
    engine: Engine,
    window: HWND,
    hooks: Option<(HHOOK, HHOOK)>,
    last_event: u32,
    guard_fullscreen: bool,
    lock_together: bool,
    /// Горячие клавиши, зарегистрированные в Windows: отправка файлов и смена режима.
    registered: [Option<Hotkey>; 2],
    slow: Sender<Job>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    /// Мы сами двигаем курсор — такое движение не считается вводом.
    static WARPING: Cell<bool> = const { Cell::new(false) };
}

pub struct InputThread {
    window: Target,
}

struct SystemProbe {
    guard_fullscreen: bool,
}

impl Probe for SystemProbe {
    fn is_down(&self, vk: u16) -> bool {
        unsafe { GetAsyncKeyState(vk as i32) as u16 & 0x8000 != 0 }
    }
    fn is_blocked(&self) -> bool {
        self.guard_fullscreen && game_in_foreground()
    }
}

/// Полноэкранное окно, которое спрятало или заперло курсор, — почти наверняка
/// игра. Видео на весь экран переходу не мешает.
fn game_in_foreground() -> bool {
    unsafe {
        let window = GetForegroundWindow();
        if window.is_invalid() {
            return false;
        }
        let mut rect = RECT::default();
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        if GetWindowRect(window, &mut rect).is_err() || !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return false;
        }
        let m = info.rcMonitor;
        if rect.left > m.left || rect.top > m.top || rect.right < m.right || rect.bottom < m.bottom {
            return false;
        }
        let mut cursor = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
        let hidden = GetCursorInfo(&mut cursor).is_ok() && cursor.flags != CURSOR_SHOWING;
        let mut clip = RECT::default();
        let clipped = GetClipCursor(&mut clip).is_ok()
            && (clip.right - clip.left < GetSystemMetrics(SM_CXVIRTUALSCREEN)
                || clip.bottom - clip.top < GetSystemMetrics(SM_CYVIRTUALSCREEN));
        hidden || clipped
    }
}

fn settings(c: &Config) -> Settings {
    Settings {
        speed: c.speed,
        switch_delay: Duration::from_millis(c.switch_delay_ms as u64),
        corner_guard: c.corner_guard,
        whole_edge: c.whole_edge,
        hotkeys: c.hotkeys.clone(),
    }
}

fn cursor() -> (i32, i32) {
    let mut p = POINT::default();
    let _ = unsafe { GetCursorPos(&mut p) };
    (p.x, p.y)
}

impl InputThread {
    pub fn start(hub: Arc<Hub>) -> Self {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || run(hub, tx));
        Self { window: rx.recv().expect("поток ввода не запустился") }
    }
    pub fn refresh(&self) {
        self.window.post(WM_REFRESH);
    }
}

/// Переключить управление по команде из окна или трея.
pub fn request_toggle() {
    if let Ok(w) = unsafe { FindWindowExW(None, None, windows::core::w!("KvmShareInput"), None) } {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(w, Some(&mut pid)) };
        if pid == std::process::id() {
            Target::new(w).post(WM_TOGGLE);
        }
    }
}

fn run(hub: Arc<Hub>, ready: Sender<Target>) {
    let (slow, jobs) = mpsc::channel::<Job>();
    let h = hub.clone();
    thread::spawn(move || {
        for job in jobs {
            job(&h);
        }
    });

    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        let style = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let window = create_window("KvmShareInput", Some(window_proc), style).expect("окно ввода");
        // Почти прозрачное, но «твёрдое» для мыши: над ним курсор не рисуется.
        let _ = SetLayeredWindowAttributes(window, COLORREF(0), 1, LWA_ALPHA);
        let _ = WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION);
        SetTimer(Some(window), TIMER_WATCHDOG, 1000, None);
        // Экран блокировки, UAC и Ctrl+Alt+Del забирают ввод себе.
        SetWinEventHook(EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_DESKTOPSWITCH, None, Some(desktop_switched), 0, 0, WINEVENT_OUTOFCONTEXT);

        let config = hub.config();
        STATE.set(Some(State {
            engine: Engine::new(settings(&config), super::screens()),
            hub,
            window,
            hooks: None,
            last_event: GetTickCount(),
            guard_fullscreen: config.block_in_fullscreen,
            lock_together: config.lock_together,
            registered: [None; 2],
            slow,
        }));
        refresh();
        let _ = ready.send(Target::new(window));
        message_loop();
    }
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    const WTS_SESSION_LOCK: usize = 7;
    match message {
        WM_REFRESH => refresh(),
        WM_TOGGLE => {
            act(|s| s.engine.toggle(cursor(), &SystemProbe { guard_fullscreen: false }));
        }
        WM_SETCURSOR => {
            unsafe { SetCursor(None) };
            return LRESULT(1);
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE => {
            // Windows меняет мониторы по одному — ждём, пока всё уляжется.
            unsafe { SetTimer(Some(window), TIMER_SCREENS, 400, None) };
        }
        WM_TIMER if w.0 == TIMER_SCREENS => {
            let _ = unsafe { KillTimer(Some(window), TIMER_SCREENS) };
            slow(|hub| hub.screens_changed());
        }
        WM_TIMER if w.0 == TIMER_WATCHDOG => watchdog(),
        WM_HOTKEY if w.0 as i32 == HOTKEY_SEND => slow(send_files),
        WM_HOTKEY if w.0 as i32 == HOTKEY_MONITOR => slow(|hub| hub.toggle_mode()),
        WM_WTSSESSION_CHANGE if w.0 == WTS_SESSION_LOCK => {
            act(|s| {
                let mut actions = s.engine.reset();
                if s.lock_together {
                    actions.push(Action::Send(Ctl::LockScreen));
                }
                actions
            });
        }
        _ => return unsafe { DefWindowProcW(window, message, w, l) },
    }
    LRESULT(0)
}

unsafe extern "system" fn desktop_switched(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    act(|s| s.engine.reset());
}

fn slow(job: impl FnOnce(&Arc<Hub>) + Send + 'static) {
    STATE.with_borrow(|s| {
        if let Some(s) = s {
            let _ = s.slow.send(Box::new(job));
        }
    });
}

fn send_files(hub: &Arc<Hub>) {
    if let Some(p) = hub.platform() {
        p.send_clipboard_files();
    }
}

/// Изменить состояние и выполнить получившиеся действия.
fn act(f: impl FnOnce(&mut State) -> Vec<Action>) {
    let actions = STATE.with(|cell| match cell.try_borrow_mut() {
        Ok(mut s) => s.as_mut().map(f).unwrap_or_default(),
        Err(_) => Vec::new(),
    });
    perform(actions);
}

fn perform(actions: Vec<Action>) {
    if actions.is_empty() {
        return;
    }
    let Some((hub, window, park)) =
        STATE.with_borrow(|s| s.as_ref().map(|s| (s.hub.clone(), s.window, s.engine.park())))
    else {
        return;
    };
    for action in actions {
        match action {
            Action::Send(message) => {
                hub.send(message);
            }
            Action::Warp(x, y) => {
                WARPING.set(true);
                let _ = unsafe { SetCursorPos(x, y) };
                WARPING.set(false);
            }
            Action::Engaged(on) => {
                engage(window, park, on);
                slow(move |hub| hub.ui(|ui| ui.engaged = on));
            }
            Action::Locked(on) => slow(move |hub| {
                hub.ui(|ui| ui.locked = on);
                hub.notify("KVM Share", if on { "Курсор закреплён на текущем экране" } else { "Курсор снова ходит между экранами" });
            }),
            Action::GameMode(on) => slow(move |hub| {
                hub.ui(|ui| ui.game = on);
                hub.notify("KVM Share", if on { "Режим игры включён" } else { "Режим игры выключен" });
            }),
            Action::SendFiles => slow(send_files),
            Action::Quit => slow(super::system::quit),
        }
    }
}

/// Спрятать локальный курсор и не давать ПК заснуть, пока работаем на втором.
fn engage(window: HWND, park: (i32, i32), on: bool) {
    unsafe {
        if on {
            let _ = ClipCursor(None);
            let (x, y) = (park.0 - CLOAK / 2, park.1 - CLOAK / 2);
            let _ = SetWindowPos(window, Some(HWND_TOPMOST), x, y, CLOAK, CLOAK, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        } else {
            let _ = ShowWindow(window, SW_HIDE);
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

fn refresh() {
    act(|s| {
        let config = s.hub.config();
        let layout = s.hub.is_connected().then(|| s.hub.layout()).flatten();
        let local = layout.as_ref().map_or_else(super::screens, |l| l.local.clone());
        s.engine.set_settings(settings(&config));
        s.guard_fullscreen = config.block_in_fullscreen;
        s.lock_together = config.lock_together;
        // Хуки нужны, только пока есть чем управлять.
        let need_hooks = layout.is_some();
        let actions = s.engine.set_layout(local, layout);
        if need_hooks != s.hooks.is_some() {
            if need_hooks { install(s) } else { uninstall(s) }
        }
        // Без хуков (управляемый ПК, режим монитора) хватает обычной горячей клавиши.
        let wanted = [
            Some(config.hotkeys.send_files).filter(|h| h.vk != 0 && !need_hooks && (config.role == Some(Role::Controlled) || config.mode == Mode::Monitor)),
            Some(config.hotkeys.monitor).filter(|h| h.vk != 0 && config.role.is_some()),
        ];
        for (i, id) in [HOTKEY_SEND, HOTKEY_MONITOR].into_iter().enumerate() {
            if wanted[i] != s.registered[i] {
                register_hotkey(s.window, id, wanted[i]);
                s.registered[i] = wanted[i];
            }
        }
        actions
    });
}

fn register_hotkey(window: HWND, id: i32, hotkey: Option<Hotkey>) {
    unsafe {
        let _ = UnregisterHotKey(Some(window), id);
        if let Some(h) = hotkey {
            let mut mods = MOD_NOREPEAT;
            for (on, flag) in [(h.mods.ctrl, MOD_CONTROL), (h.mods.alt, MOD_ALT), (h.mods.shift, MOD_SHIFT), (h.mods.win, MOD_WIN)] {
                if on {
                    mods |= flag;
                }
            }
            if RegisterHotKey(Some(window), id, mods, h.vk as u32).is_err() {
                log::warn!("горячая клавиша {id} занята другой программой");
            }
        }
    }
}

fn install(s: &mut State) {
    unsafe {
        let module = Some(super::module());
        match (
            SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0),
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), module, 0),
        ) {
            (Ok(m), Ok(k)) => s.hooks = Some((m, k)),
            (m, k) => {
                log::error!("не удалось установить перехват ввода");
                for hook in [m, k].into_iter().flatten() {
                    let _ = UnhookWindowsHookEx(hook);
                }
            }
        }
        s.last_event = GetTickCount();
    }
}

fn uninstall(s: &mut State) {
    if let Some((m, k)) = s.hooks.take() {
        unsafe {
            let _ = UnhookWindowsHookEx(m);
            let _ = UnhookWindowsHookEx(k);
        }
    }
}

/// Если хук однажды не уложился в срок, Windows молча его отключает.
fn watchdog() {
    act(|s| {
        if s.hooks.is_some() {
            let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
            let known = unsafe { GetLastInputInfo(&mut info) }.as_bool();
            let ahead = info.dwTime.wrapping_sub(s.last_event);
            if known && ahead > HOOK_LOST_MS && ahead < u32::MAX / 2 {
                log::debug!("ввод идёт мимо хуков, переустанавливаю");
                uninstall(s);
                install(s);
            }
        }
        Vec::new()
    });
}

/// Передать событие автомату. `true` — локальная система его не увидит.
fn feed(f: impl FnOnce(&mut Engine, &SystemProbe) -> Verdict) -> bool {
    if WARPING.get() {
        return false;
    }
    let verdict = STATE.with(|cell| {
        let mut state = cell.try_borrow_mut().ok()?;
        let s = state.as_mut()?;
        s.last_event = unsafe { GetTickCount() };
        let probe = SystemProbe { guard_fullscreen: s.guard_fullscreen };
        Some(f(&mut s.engine, &probe))
    });
    let Some(verdict) = verdict else { return false };
    perform(verdict.actions);
    verdict.swallow
}

unsafe extern "system" fn mouse_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let data = unsafe { &*(l.0 as *const MSLLHOOKSTRUCT) };
        let high = (data.mouseData >> 16) as u16;
        let x_button = if high == 1 { Button::X1 } else { Button::X2 };
        let button = |b, down| feed(|e, _| e.button(b, down));
        let swallow = match w.0 as u32 {
            // Хук вызывается до сдвига курсора: разница между точкой назначения
            // и текущим положением — это и есть движение мыши.
            WM_MOUSEMOVE => feed(|e, p| e.mouse_move(cursor(), (data.pt.x, data.pt.y), Instant::now(), p)),
            WM_LBUTTONDOWN => button(Button::Left, true),
            WM_LBUTTONUP => button(Button::Left, false),
            WM_RBUTTONDOWN => button(Button::Right, true),
            WM_RBUTTONUP => button(Button::Right, false),
            WM_MBUTTONDOWN => button(Button::Middle, true),
            WM_MBUTTONUP => button(Button::Middle, false),
            WM_XBUTTONDOWN => button(x_button, true),
            WM_XBUTTONUP => button(x_button, false),
            WM_MOUSEWHEEL => feed(|e, _| e.wheel(false, high as i16 as i32)),
            WM_MOUSEHWHEEL => feed(|e, _| e.wheel(true, high as i16 as i32)),
            _ => false,
        };
        if swallow {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, w, l) }
}

unsafe extern "system" fn keyboard_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let data = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
        let down = matches!(w.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        // Для AltGr Windows сама добавляет левый Ctrl (скан-код 0x21D):
        // второй ПК сделает то же самое, поэтому такой Ctrl не передаём.
        let phantom = data.scanCode & 0x200 != 0;
        const VK_PACKET: u32 = 0xE7;
        let swallow = if phantom {
            down && feed(|e, _| Verdict { swallow: e.is_remote(), ..Default::default() })
        } else if data.vkCode == VK_PACKET || data.vkCode > 0xFF {
            false
        } else {
            let key = Key {
                vk: data.vkCode as u16,
                scan: data.scanCode as u16,
                extended: data.flags.contains(LLKHF_EXTENDED),
            };
            feed(|e, p| e.key(key, down, cursor(), p))
        };
        if swallow {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, w, l) }
}

/// Отправить файлы, брошенные в окно программы.
pub fn push_paths(hub: &Arc<Hub>, paths: Vec<std::path::PathBuf>) {
    let hub = hub.clone();
    thread::spawn(move || transfer::push(&hub, paths));
}
