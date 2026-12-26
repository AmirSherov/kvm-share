//! Общий буфер обмена: текст с оформлением, картинки и файлы.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{OleInitialize, OleSetClipboard};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::HSTRING;

use super::files::{RemoteFiles, global};
use super::{Target, create_window, message_loop};
use crate::hub::Hub;
use crate::net;
use crate::proto::ClipItem;
use crate::transfer;

const CF_TEXT: u32 = 13; // CF_UNICODETEXT
const CF_DIB: u32 = 8;
const CF_HDROP: u32 = 15;
const WM_INCOMING: u32 = WM_APP + 1;
const TIMER_READ: usize = 1;
/// Программы кладут форматы по очереди — даём им закончить.
const SETTLE_MS: u32 = 80;
const MAX_ITEM: usize = 150 << 20;

/// Форматы, которые переносятся байт в байт.
const NAMED: [&str; 3] = ["HTML Format", "Rich Text Format", "PNG"];
/// Так менеджеры паролей просят не сохранять и не пересылать содержимое.
const PRIVATE: [&str; 2] = ["ExcludeClipboardContentFromMonitorProcessing", "Clipboard Viewer Ignore"];

pub enum Incoming {
    Items(Vec<ClipItem>),
    Files(u64),
    SendFiles,
}

pub struct ClipboardThread {
    window: Target,
    tx: Mutex<Sender<Incoming>>,
}

struct State {
    hub: Arc<Hub>,
    window: HWND,
    rx: Receiver<Incoming>,
    ours: Option<windows::Win32::System::Com::IDataObject>,
    /// Отпечаток последнего общего содержимого. Менеджеры буфера обмена любят
    /// перезаписывать его от своего имени — без проверки оно ходило бы по кругу.
    last: Option<u64>,
}

fn fingerprint(items: &[ClipItem]) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    // Оформление могут отбросить, поэтому при наличии текста сверяем только его.
    let text = items.iter().find_map(|i| if let ClipItem::Text(t) = i { Some(t) } else { None });
    match text {
        Some(t) => t.replace("\r\n", "\n").hash(&mut h),
        None => {
            for i in items {
                match i {
                    ClipItem::Text(t) => t.hash(&mut h),
                    ClipItem::Named(n, d) => (n, d).hash(&mut h),
                    ClipItem::Dib(d) => d.hash(&mut h),
                }
            }
        }
    }
    h.finish()
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

impl ClipboardThread {
    pub fn start(hub: Arc<Hub>) -> Self {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready) = mpsc::channel();
        thread::spawn(move || unsafe {
            let _ = OleInitialize(None);
            let window = create_window("KvmShareClipboard", Some(window_proc), WINDOW_EX_STYLE(0)).expect("окно буфера обмена");
            let _ = AddClipboardFormatListener(window);
            STATE.set(Some(State { hub, window, rx, ours: None, last: None }));
            let _ = ready_tx.send(Target::new(window));
            message_loop();
        });
        Self { window: ready.recv().expect("поток буфера обмена не запустился"), tx: Mutex::new(tx) }
    }

    pub fn put(&self, message: Incoming) {
        let _ = self.tx.lock().unwrap().send(message);
        self.window.post(WM_INCOMING);
    }
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match message {
        WM_CLIPBOARDUPDATE => {
            unsafe { SetTimer(Some(window), TIMER_READ, SETTLE_MS, None) };
        }
        WM_TIMER if w.0 == TIMER_READ => {
            let _ = unsafe { KillTimer(Some(window), TIMER_READ) };
            with_state(changed);
        }
        WM_INCOMING => with_state(incoming),
        _ => return unsafe { DefWindowProcW(window, message, w, l) },
    }
    LRESULT(0)
}

fn with_state(f: impl FnOnce(&mut State)) {
    STATE.with(|cell| {
        if let Ok(mut s) = cell.try_borrow_mut()
            && let Some(s) = s.as_mut()
        {
            f(s);
        }
    });
}

struct Open;

impl Open {
    /// Буфер обмена — единоличный ресурс, его часто держит кто-то ещё.
    fn new(window: HWND) -> Option<Self> {
        for _ in 0..25 {
            if unsafe { OpenClipboard(Some(window)) }.is_ok() {
                return Some(Self);
            }
            thread::sleep(Duration::from_millis(20));
        }
        log::debug!("буфер обмена занят другой программой");
        None
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn format(name: &str) -> u32 {
    unsafe { RegisterClipboardFormatW(&HSTRING::from(name)) }
}

fn has(format: u32) -> bool {
    unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

fn read(format: u32) -> Option<Vec<u8>> {
    if !has(format) {
        return None;
    }
    unsafe {
        let handle = HGLOBAL(GetClipboardData(format).ok()?.0);
        let size = GlobalSize(handle);
        let from = GlobalLock(handle) as *const u8;
        if from.is_null() {
            return None;
        }
        let data = (size <= MAX_ITEM).then(|| std::slice::from_raw_parts(from, size).to_vec());
        let _ = GlobalUnlock(handle);
        data
    }
}

pub fn dropped_files(drop: HDROP) -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    unsafe {
        (0..DragQueryFileW(drop, u32::MAX, None))
            .map(|i| {
                let mut buffer = vec![0u16; DragQueryFileW(drop, i, None) as usize + 1];
                let n = DragQueryFileW(drop, i, Some(&mut buffer)) as usize;
                PathBuf::from(std::ffi::OsString::from_wide(&buffer[..n]))
            })
            .collect()
    }
}

fn read_files() -> Vec<PathBuf> {
    if !has(CF_HDROP) {
        return Vec::new();
    }
    unsafe { GetClipboardData(CF_HDROP) }.map(|h| dropped_files(HDROP(h.0))).unwrap_or_default()
}

fn text_from(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).take_while(|c| *c != 0).collect();
    String::from_utf16_lossy(&units)
}

fn changed_by_us() -> bool {
    let mut pid = 0;
    if let Ok(owner) = unsafe { GetClipboardOwner() } {
        unsafe { GetWindowThreadProcessId(owner, Some(&mut pid)) };
    }
    pid == std::process::id()
}

/// Локальный буфер обмена изменился — поделиться со вторым ПК.
fn changed(s: &mut State) {
    if changed_by_us() {
        return; // это содержимое пришло со второго ПК
    }
    s.ours = None;
    let config = s.hub.config();
    if !s.hub.is_connected() || !(config.sync_clipboard || config.sync_clipboard_files) {
        return;
    }
    let mut items = Vec::new();
    let files;
    {
        let Some(_open) = Open::new(s.window) else { return };
        if PRIVATE.iter().any(|f| has(format(f))) {
            return;
        }
        files = read_files();
        if files.is_empty() && config.sync_clipboard {
            if let Some(text) = read(CF_TEXT) {
                items.push(ClipItem::Text(text_from(&text)));
            }
            for name in NAMED {
                if let Some(data) = read(format(name)) {
                    items.push(ClipItem::Named(name.into(), data));
                }
            }
            // DIB есть почти у любой картинки, но у текста из Office он лишний.
            if !items.iter().any(|i| matches!(i, ClipItem::Text(_)))
                && let Some(data) = read(CF_DIB)
            {
                items.push(ClipItem::Dib(data));
            }
        }
    }
    if !files.is_empty() {
        if config.sync_clipboard_files {
            s.last = None;
            transfer::offer_clipboard(&s.hub, files);
        }
    } else if !items.is_empty() {
        let print = Some(fingerprint(&items));
        if s.last != print {
            s.last = print;
            net::send_clipboard(&s.hub, &items);
        }
    }
}

fn incoming(s: &mut State) {
    while let Ok(message) = s.rx.try_recv() {
        match message {
            Incoming::Items(items) => {
                s.last = Some(fingerprint(&items));
                write(s, &items);
            }
            Incoming::Files(offer) => {
                s.last = None;
                let object = RemoteFiles::create(s.hub.clone(), offer);
                for _ in 0..25 {
                    if unsafe { OleSetClipboard(&object) }.is_ok() {
                        s.ours = Some(object);
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
            Incoming::SendFiles => {
                if s.ours.is_some() && changed_by_us() {
                    s.hub.notify("KVM Share", "Эти файлы уже на втором ПК");
                    continue;
                }
                let files = Open::new(s.window).map(|_open| read_files()).unwrap_or_default();
                if files.is_empty() {
                    s.hub.notify("Нечего отправлять", "Сначала скопируйте файлы в Проводнике (Ctrl+C)");
                } else {
                    transfer::push(&s.hub, files);
                }
            }
        }
    }
}

fn write(s: &mut State, items: &[ClipItem]) {
    let Some(_open) = Open::new(s.window) else { return };
    s.ours = None;
    if unsafe { EmptyClipboard() }.is_err() {
        return;
    }
    let put = |format: u32, bytes: &[u8]| {
        if let Ok(handle) = global(bytes)
            && unsafe { SetClipboardData(format, Some(HANDLE(handle.0))) }.is_err()
        {
            let _ = unsafe { GlobalFree(Some(handle)) };
        }
    };
    for item in items {
        match item {
            ClipItem::Text(text) => {
                let bytes: Vec<u8> = text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
                put(CF_TEXT, &bytes);
            }
            ClipItem::Named(name, data) if NAMED.contains(&name.as_str()) => put(format(name), data),
            ClipItem::Named(..) => {}
            ClipItem::Dib(data) if data.len() >= 40 => put(CF_DIB, data),
            ClipItem::Dib(_) => {}
        }
    }
}
