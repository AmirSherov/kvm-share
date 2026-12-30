//! Общее состояние программы: связывает сеть, ввод, буфер обмена и окно.

use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::{Duration, Instant};

use crate::config::{Config, Mode, Peer, Role};
use crate::geometry::{Desktop, Layout, Rect};
use crate::proto::{Bulk, ClipItem, Ctl};
use crate::transfer::Transfers;
use crate::transport::{Identity, Secure, new_code};

/// То, что делает операционная система. В тестах подменяется.
pub trait Platform: Send + Sync {
    fn screens(&self) -> Desktop;
    /// Применить ввод, пришедший с главного ПК.
    fn input(&self, message: &Ctl);
    /// Раскладка, настройки или связь изменились.
    fn refresh(&self);
    fn clipboard(&self, items: Vec<ClipItem>);
    fn clipboard_files(&self, offer: u64);
    fn send_clipboard_files(&self);
    fn drop_zones(&self, zones: Vec<Rect>);
    fn lock_screen(&self);
    fn notify(&self, title: &str, text: &str);
    /// Передавать картинку второго монитора (главный ПК) или показывать её
    /// (управляемый), пока канал жив.
    fn video(&self, hub: &Arc<Hub>, secure: Secure);
    /// Убрать виртуальный монитор: программа закрывается.
    fn remove_monitor(&self);
}

/// Что происходит со вторым монитором на главном ПК.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum MonitorState {
    #[default]
    Off,
    /// Драйвер ещё не установлен.
    NeedDriver,
    /// Драйвер устанавливается.
    Installing,
    Waiting,
    Active,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoStats {
    pub fps: u32,
    /// От захвата кадра до подтверждения, что он показан.
    pub delay_ms: f32,
    pub mbit: f32,
}

#[derive(Clone, Debug, Default)]
pub struct MonitorView {
    pub state: MonitorState,
    /// Место виртуального монитора среди остальных.
    pub rect: Option<Rect>,
    /// Точного разрешения экрана второго ПК в драйвере нет.
    pub missing_mode: Option<(u32, u32)>,
    pub stats: Option<VideoStats>,
    /// На управляемом ПК: он сейчас работает монитором.
    pub showing: bool,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub enum LinkState {
    #[default]
    Idle,
    /// Главный ПК ждёт подключения.
    Waiting,
    /// Управляемый ПК ищет главный.
    Searching,
    Connecting(String),
    /// Найденный ПК просит код с экрана.
    NeedCode { address: String, name: String },
    Connected,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub name: String,
    pub address: String,
    pub key: String,
    pub seen: Instant,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TransferState {
    Waiting,
    Active,
    Reconnecting,
    Done,
    Failed(String),
    Cancelled,
}

#[derive(Clone, Debug)]
pub struct TransferView {
    pub id: u64,
    pub incoming: bool,
    pub title: String,
    pub total: u64,
    pub done: u64,
    pub state: TransferState,
    pub started: Instant,
    pub finished: Option<Instant>,
    pub path: Option<PathBuf>,
}

impl TransferView {
    pub fn is_running(&self) -> bool {
        matches!(self.state, TransferState::Waiting | TransferState::Active | TransferState::Reconnecting)
    }
    pub fn speed(&self) -> f64 {
        let end = self.finished.unwrap_or_else(Instant::now);
        self.done as f64 / end.duration_since(self.started).as_secs_f64().max(0.05)
    }
}

/// Снимок для окна программы.
#[derive(Clone, Default)]
pub struct UiState {
    pub link: LinkState,
    pub peer_name: String,
    pub error: Option<String>,
    pub latency_us: Option<u64>,
    pub local: Desktop,
    pub remote: Option<Desktop>,
    pub engaged: bool,
    pub locked: bool,
    pub game: bool,
    /// Код сопряжения, пока главный ПК принимает новое устройство.
    pub code: Option<String>,
    pub found: Vec<Found>,
    pub transfers: Vec<TransferView>,
    pub monitor: MonitorView,
}

pub struct ConnectRequest {
    pub address: String,
    pub code: Option<String>,
}

pub struct Link<T> {
    pub id: u64,
    pub tx: Sender<T>,
    pub socket: TcpStream,
}

pub struct Hub {
    pub dir: PathBuf,
    pub identity: Identity,
    config: RwLock<Config>,
    ui: Mutex<UiState>,
    pub control: Mutex<Option<Link<Ctl>>>,
    pub bulk: Mutex<Option<Link<Bulk>>>,
    /// Канал картинки: номер сессии и её соединение.
    pub video: Mutex<Option<(u64, TcpStream)>>,
    /// Главный ПК просит показывать картинку (на управляемом).
    pub video_wanted: AtomicBool,
    pub transfers: Transfers,
    pub connect_request: Mutex<Option<ConnectRequest>>,
    pub pairing: Mutex<PairingGuard>,
    platform: OnceLock<Box<dyn Platform>>,
    repaint: Mutex<Option<Box<dyn Fn() + Send>>>,
    next_id: AtomicU64,
    /// Меняется, когда сеть нужно перезапустить (роль, порт).
    pub epoch: AtomicU64,
    pub stopping: AtomicBool,
}

/// Счётчики неудачных кодов.
#[derive(Default)]
pub struct PairingGuard {
    pub failures: u32,
}

impl Hub {
    pub fn new(dir: PathBuf, config: Config, identity: Identity) -> Arc<Self> {
        let hub = Arc::new(Self {
            dir,
            identity,
            config: RwLock::new(config),
            ui: Mutex::default(),
            control: Mutex::default(),
            bulk: Mutex::default(),
            video: Mutex::default(),
            video_wanted: AtomicBool::new(false),
            transfers: Transfers::default(),
            connect_request: Mutex::default(),
            pairing: Mutex::default(),
            platform: OnceLock::new(),
            repaint: Mutex::new(None),
            next_id: AtomicU64::new(1),
            epoch: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
        });
        let config = hub.config();
        if config.role == Some(Role::Main) && config.peer.is_none() {
            hub.open_pairing();
        }
        hub
    }

    pub fn set_platform(&self, platform: Box<dyn Platform>) {
        let screens = platform.screens();
        let _ = self.platform.set(platform);
        self.ui(|ui| ui.local = screens);
    }
    pub fn platform(&self) -> Option<&dyn Platform> {
        self.platform.get().map(|p| p.as_ref())
    }
    /// Чем будить окно; `None`, пока оно закрыто.
    pub fn set_repaint(&self, f: Option<Box<dyn Fn() + Send>>) {
        *self.repaint.lock().unwrap() = f;
    }

    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn config(&self) -> Config {
        self.config.read().unwrap().clone()
    }

    /// Изменить настройки и сразу сохранить их на диск.
    pub fn update_config(&self, change: impl FnOnce(&mut Config)) {
        let (config, restart) = {
            let mut guard = self.config.write().unwrap();
            let before = guard.clone();
            change(&mut guard);
            if *guard == before {
                return;
            }
            (guard.clone(), before.role != guard.role || before.port != guard.port)
        };
        if let Err(e) = config.save(&self.dir) {
            log::error!("не удалось сохранить настройки: {e}");
            self.ui(|ui| ui.error = Some(format!("Не удалось сохранить настройки: {e}")));
        }
        if restart {
            self.restart_network();
        }
        if let Some(p) = self.platform() {
            p.refresh();
        }
    }

    pub fn restart_network(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.disconnect();
    }

    /// Прочитать или изменить состояние окна; окно перерисуется.
    pub fn ui<R>(&self, f: impl FnOnce(&mut UiState) -> R) -> R {
        let result = f(&mut self.ui.lock().unwrap());
        if let Some(repaint) = self.repaint.lock().unwrap().as_ref() {
            repaint();
        }
        result
    }
    /// Доступ только на чтение, без перерисовки.
    pub fn peek(&self) -> MutexGuard<'_, UiState> {
        self.ui.lock().unwrap()
    }

    pub fn send(&self, message: Ctl) -> bool {
        self.control.lock().unwrap().as_ref().is_some_and(|l| l.tx.send(message).is_ok())
    }
    pub fn send_bulk(&self, message: Bulk) -> bool {
        self.bulk.lock().unwrap().as_ref().is_some_and(|l| l.tx.send(message).is_ok())
    }
    pub fn is_connected(&self) -> bool {
        self.control.lock().unwrap().is_some()
    }

    pub fn disconnect(&self) {
        if let Some(link) = self.control.lock().unwrap().take() {
            let _ = link.socket.shutdown(std::net::Shutdown::Both);
        }
        self.drop_bulk();
        self.drop_video();
    }
    pub fn drop_video(&self) {
        if let Some((_, socket)) = self.video.lock().unwrap().take() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Сменить режим. На управляемом ПК это просьба к главному.
    pub fn set_mode(&self, mode: Mode) {
        if self.config().role == Some(Role::Controlled) {
            self.send(Ctl::Monitor(mode == Mode::Monitor));
            return;
        }
        if self.config().mode != mode {
            self.update_config(|c| c.mode = mode);
            self.layout_changed();
        }
    }
    pub fn toggle_mode(&self) {
        let monitor = match self.config().role {
            Some(Role::Controlled) => self.video_wanted.load(Ordering::SeqCst),
            _ => self.config().mode == Mode::Monitor,
        };
        self.set_mode(if monitor { Mode::Share } else { Mode::Monitor });
    }

    pub fn drop_bulk(&self) {
        if let Some(link) = self.bulk.lock().unwrap().take() {
            let _ = link.socket.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Показать код и принимать новое устройство.
    pub fn open_pairing(&self) {
        self.pairing.lock().unwrap().failures = 0;
        self.ui(|ui| ui.code = Some(new_code()));
    }
    pub fn close_pairing(&self) {
        self.ui(|ui| ui.code = None);
    }

    pub fn paired_with(&self, key: &str) -> bool {
        self.config.read().unwrap().peer.as_ref().is_some_and(|p| p.key == key)
    }

    /// Забыть второй ПК; `tell` — предупредить его.
    pub fn unpair(&self, tell: bool) {
        if tell && self.send(Ctl::Unpair) {
            std::thread::sleep(Duration::from_millis(150));
        }
        self.update_config(|c| {
            c.peer = None;
            c.placement = None;
            c.monitor_placement = None;
        });
        self.restart_network();
        if self.config().role == Some(Role::Main) {
            self.open_pairing();
        }
    }

    pub fn remember_peer(&self, name: &str, key: &str, address: &str) {
        self.update_config(|c| {
            if c.peer.as_ref().is_none_or(|p| p.key != key) {
                c.placement = None;
            }
            c.peer = Some(Peer { name: name.into(), key: key.into(), address: address.into() });
        });
    }

    /// Действующая раскладка экранов главного ПК, если второй на связи.
    pub fn layout(&self) -> Option<Layout> {
        let config = self.config();
        // В режиме монитора курсор переходит через край силами самой Windows.
        if config.role != Some(Role::Main) || config.mode == Mode::Monitor {
            return None;
        }
        let ui = self.peek();
        let remote = ui.remote.clone()?;
        ui.local.primary()?;
        Some(Layout::new(ui.local.clone(), remote, config.placement))
    }

    /// Мониторы этого ПК изменились.
    pub fn screens_changed(&self) {
        let Some(platform) = self.platform() else { return };
        let screens = platform.screens();
        if !screens.is_sane() || self.peek().local == screens {
            return;
        }
        self.ui(|ui| ui.local = screens.clone());
        self.send(Ctl::Screens(screens));
        self.layout_changed();
    }

    /// Сообщить всем заинтересованным новую раскладку.
    pub fn layout_changed(&self) {
        const DEPTH: i32 = 14;
        let Some(platform) = self.platform() else { return };
        platform.refresh();
        if self.config().role == Some(Role::Main) {
            let (local, remote) = self.layout().map(|l| l.edge_strips(DEPTH)).unwrap_or_default();
            platform.drop_zones(local);
            self.send(Ctl::Edges(remote));
        }
    }

    pub fn notify(&self, title: &str, text: &str) {
        if let Some(p) = self.platform() {
            p.notify(title, text);
        }
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        // Обе стороны отпускают зажатое: и второй ПК, и этот, если управляли им.
        self.send(Ctl::Leave);
        if let Some(p) = self.platform() {
            p.input(&Ctl::Leave);
            p.remove_monitor();
        }
        std::thread::sleep(Duration::from_millis(60));
        self.disconnect();
    }
    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }
}
