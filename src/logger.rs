//! Журнал в `%LOCALAPPDATA%\kvm-share\kvm-share.log`. Нажатия клавиш и
//! содержимое буфера обмена в него никогда не пишутся.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use log::{LevelFilter, Log, Metadata, Record};
use windows::Win32::System::SystemInformation::GetLocalTime;

const MAX_SIZE: u64 = 2 << 20;

struct Logger(Mutex<Option<File>>);

static PATH: OnceLock<PathBuf> = OnceLock::new();

pub fn path() -> PathBuf {
    PATH.get().cloned().unwrap_or_default()
}

pub fn default_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map_or_else(|| PathBuf::from("."), PathBuf::from).join("kvm-share")
}

pub fn init(dir: &Path) {
    let _ = fs::create_dir_all(dir);
    let path = dir.join("kvm-share.log");
    if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_SIZE) {
        let _ = fs::rename(&path, dir.join("kvm-share.old.log"));
    }
    let file = OpenOptions::new().create(true).append(true).open(&path).ok();
    let _ = PATH.set(path);
    let _ = log::set_boxed_logger(Box::new(Logger(Mutex::new(file))));
    log::set_max_level(LevelFilter::Debug);
    std::panic::set_hook(Box::new(|info| log::error!("сбой: {info}")));
}

impl Log for Logger {
    fn enabled(&self, m: &Metadata) -> bool {
        m.target().starts_with("kvm_share")
    }
    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let t = unsafe { GetLocalTime() };
        if let Ok(mut file) = self.0.lock()
            && let Some(file) = file.as_mut()
        {
            // Одной записью, чтобы строка не порвалась при завершении программы.
            let line = format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} {:5} {}\n",
                t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds, record.level(), record.args()
            );
            let _ = file.write_all(line.as_bytes());
        }
    }
    fn flush(&self) {}
}
