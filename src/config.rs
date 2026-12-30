//! Настройки: `%APPDATA%\kvm-share\config.toml`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::geometry::Placement;
use crate::proto::DEFAULT_PORT;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Мышь и клавиатура этого ПК управляют обоими.
    Main,
    /// Этим ПК управляют.
    Controlled,
}

/// Чем служит второй ПК.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Отдельный компьютер под общей мышью и клавиатурой.
    #[default]
    Share,
    /// Дополнительный монитор главного ПК.
    Monitor,
}

/// Сколько трафика тратить на картинку второго монитора.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    Economy,
    #[default]
    Normal,
    Best,
}

impl Quality {
    /// Бит в секунду для экрана такого размера.
    pub fn bitrate(self, width: u32, height: u32, fps: u32) -> u32 {
        let per_pixel = match self {
            Quality::Economy => 0.07,
            Quality::Normal => 0.2,
            Quality::Best => 0.45,
        };
        ((width * height * fps) as f64 * per_pixel).clamp(3e6, 150e6) as u32
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

/// Сочетание клавиш; `vk == 0` — отключено.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hotkey {
    pub vk: u16,
    #[serde(flatten)]
    pub mods: Mods,
}

impl Hotkey {
    pub const fn new(vk: u16, ctrl: bool, alt: bool) -> Self {
        Self { vk, mods: Mods { ctrl, alt, shift: false, win: false } }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hotkeys {
    pub toggle: Hotkey,
    pub send_files: Hotkey,
    pub lock: Hotkey,
    pub game: Hotkey,
    pub quit: Hotkey,
    pub monitor: Hotkey,
}

impl Default for Hotkeys {
    fn default() -> Self {
        Self {
            toggle: Hotkey::new(0x78, false, false),              // F9
            send_files: Hotkey::new(b'S' as u16, true, true),
            lock: Hotkey::new(b'L' as u16, true, true),
            game: Hotkey::new(b'G' as u16, true, true),
            quit: Hotkey::new(b'Q' as u16, true, true),
            monitor: Hotkey::new(b'M' as u16, true, true),
        }
    }
}

/// Второй ПК, с которым выполнено сопряжение.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    pub name: String,
    /// Публичный ключ в hex — по нему ПК узнают друг друга.
    pub key: String,
    /// Последний рабочий адрес (для управляемого ПК).
    #[serde(default)]
    pub address: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub role: Option<Role>,
    pub name: String,
    pub port: u16,
    /// Приватный ключ, зашифрованный DPAPI текущего пользователя (hex).
    pub secret: String,
    pub peer: Option<Peer>,
    pub placement: Option<Placement>,
    pub mode: Mode,
    /// Где второй монитор стоит относительно остальных.
    pub monitor_placement: Option<Placement>,
    pub monitor_quality: Quality,

    pub speed: f64,
    pub switch_delay_ms: u32,
    pub corner_guard: i32,
    pub whole_edge: bool,
    pub block_in_fullscreen: bool,
    pub lock_together: bool,

    pub sync_clipboard: bool,
    pub sync_clipboard_files: bool,
    pub edge_drop: bool,
    pub download_dir: Option<PathBuf>,

    pub hotkeys: Hotkeys,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            role: None,
            name: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "ПК".into()),
            port: DEFAULT_PORT,
            secret: String::new(),
            peer: None,
            placement: None,
            mode: Mode::default(),
            monitor_placement: None,
            monitor_quality: Quality::default(),
            speed: 1.0,
            switch_delay_ms: 0,
            corner_guard: 24,
            whole_edge: true,
            block_in_fullscreen: true,
            lock_together: false,
            sync_clipboard: true,
            sync_clipboard_files: true,
            edge_drop: true,
            download_dir: None,
            hotkeys: Hotkeys::default(),
        }
    }
}

impl Config {
    pub fn default_dir() -> PathBuf {
        std::env::var_os("APPDATA").map_or_else(|| PathBuf::from("."), PathBuf::from).join("kvm-share")
    }

    pub fn load(dir: &Path) -> Self {
        let path = dir.join("config.toml");
        let mut config = match fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                // Не теряем испорченный файл: в нём ключ и сопряжение.
                let _ = fs::copy(&path, dir.join("config.broken.toml"));
                log::error!("файл настроек повреждён, беру значения по умолчанию: {e}");
                Config::default()
            }),
            Err(_) => Config::default(),
        };
        config.speed = if config.speed.is_finite() { config.speed.clamp(0.1, 5.0) } else { 1.0 };
        config.corner_guard = config.corner_guard.clamp(0, 500);
        config.switch_delay_ms = config.switch_delay_ms.min(2000);
        config
    }

    /// Запись через временный файл: сбой питания не испортит настройки.
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let text = toml::to_string_pretty(self).map_err(io::Error::other)?;
        let tmp = dir.join("config.toml.tmp");
        fs::write(&tmp, text)?;
        fs::rename(tmp, dir.join("config.toml"))
    }

    pub fn downloads(&self) -> PathBuf {
        self.download_dir.clone().unwrap_or_else(|| {
            std::env::var_os("USERPROFILE")
                .map_or_else(|| PathBuf::from("."), PathBuf::from)
                .join("Downloads")
                .join("KVM Share")
        })
    }
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = Config::load(dir.path());
        assert_eq!(c, Config::default());
        c.role = Some(Role::Main);
        c.peer = Some(Peer { name: "Ноут".into(), key: "ab".into(), address: String::new() });
        c.placement = Some(Placement { x: -10.5, y: 3.0 });
        c.hotkeys.game = Hotkey::default();
        c.mode = Mode::Monitor;
        c.monitor_quality = Quality::Best;
        c.save(dir.path()).unwrap();
        let loaded = Config::load(dir.path());
        assert_eq!(loaded.role, c.role);
        assert_eq!(loaded.peer, c.peer);
        assert_eq!(loaded.placement, c.placement);
        assert_eq!((loaded.mode, loaded.monitor_quality), (c.mode, c.monitor_quality));
        assert_eq!(loaded.hotkeys, c.hotkeys, "отключённая клавиша остаётся отключённой");
    }

    #[test]
    fn broken_config_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("config.toml"), "port = \"abc").unwrap();
        assert_eq!(Config::load(dir.path()).port, DEFAULT_PORT);
        assert!(dir.path().join("config.broken.toml").exists());
    }

    #[test]
    fn hex() {
        assert_eq!(from_hex(&to_hex(&[0, 255, 16])), Some(vec![0, 255, 16]));
        assert_eq!(from_hex("zz"), None);
        assert_eq!(from_hex("я"), None);
    }
}
