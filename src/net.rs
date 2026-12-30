//! Сеть: ожидание и поиск второго ПК, сопряжение, сессии.

use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::{Mode, Role};
use crate::hub::{Found, Hub, Link, LinkState};
use crate::proto::{Bulk, Channel, ClipItem, Ctl, Hello, MAX_BULK_MESSAGE, MAX_CONTROL_MESSAGE, MAX_VIDEO_MESSAGE, PROTOCOL, Welcome};
use crate::transfer;
use crate::transport::{Secure, new_code};

const PING_INTERVAL: Duration = Duration::from_millis(400);
/// Собеседник шлёт ping каждые 0,4 с; столько тишины — значит связи нет.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
const BULK_KEEPALIVE: Duration = Duration::from_secs(5);
const BULK_TIMEOUT: Duration = Duration::from_secs(25);
/// Обе стороны шлют что-нибудь в канал картинки не реже раза в секунду.
const VIDEO_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_millis(1000);
const MAX_HANDSHAKES: usize = 8;
const FAILURES_PER_CODE: u32 = 5;
const FAILURES_TOTAL: u32 = 20;
const MAX_CLIPBOARD: usize = 200 << 20;

/// Запустить сетевые потоки. Они сами следят за сменой роли и порта.
pub fn start(hub: &Arc<Hub>) {
    let h = hub.clone();
    thread::spawn(move || {
        while !h.is_stopping() {
            let epoch = h.epoch.load(Ordering::SeqCst);
            match h.config().role {
                Some(Role::Main) => run_main(&h, epoch),
                Some(Role::Controlled) => run_controlled(&h, epoch),
                None => thread::sleep(Duration::from_millis(200)),
            }
        }
    });
}

fn current(hub: &Hub, epoch: u64) -> bool {
    !hub.is_stopping() && hub.epoch.load(Ordering::SeqCst) == epoch
}

// ---------------------------------------------------------------- главный ПК

fn run_main(hub: &Arc<Hub>, epoch: u64) {
    let port = hub.config().port;
    let listener = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).and_then(|l| l.set_nonblocking(true).map(|()| l)) {
        Ok(l) => l,
        Err(e) => {
            log::error!("порт {port} недоступен: {e}");
            hub.ui(|ui| {
                ui.link = LinkState::Idle;
                ui.error = Some(format!("Порт {port} занят другой программой. Измените порт в настройках."));
            });
            thread::sleep(Duration::from_secs(2));
            return;
        }
    };
    log::info!("жду второй ПК на порту {port}");
    hub.ui(|ui| {
        ui.link = LinkState::Waiting;
        ui.error = None;
    });
    let h = hub.clone();
    thread::spawn(move || answer_probes(&h, epoch, port));

    let active = Arc::new(AtomicUsize::new(0));
    while current(hub, epoch) {
        let Ok((stream, address)) = listener.accept() else {
            thread::sleep(Duration::from_millis(100));
            continue;
        };
        if active.load(Ordering::Relaxed) >= MAX_HANDSHAKES {
            continue;
        }
        active.fetch_add(1, Ordering::Relaxed);
        let (hub, active) = (hub.clone(), active.clone());
        thread::spawn(move || {
            let accepted = stream.set_nonblocking(false).and_then(|()| accept(&hub, stream));
            active.fetch_sub(1, Ordering::Relaxed);
            match accepted {
                Ok(Some((secure, Channel::Control, name))) => {
                    hub.remember_peer(&name, &secure.peer_key, &address.ip().to_string());
                    run_control(&hub, secure, &name);
                }
                Ok(Some((secure, Channel::Bulk, _))) => run_bulk(&hub, secure),
                Ok(Some((secure, Channel::Video, _))) => run_video(&hub, secure),
                Ok(None) => {}
                Err(e) => log::warn!("подключение с {address} отклонено: {e}"),
            }
        });
    }
}

fn clean_name(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
    if name.trim().is_empty() { "Второй ПК".into() } else { name }
}

fn accept(hub: &Arc<Hub>, stream: TcpStream) -> io::Result<Option<(Secure, Channel, String)>> {
    let mut secure = Secure::establish(stream, &hub.identity, false)?;
    let hello: Hello = secure.reader.recv()?;
    if hello.protocol != PROTOCOL {
        secure.writer.send(&Welcome::ProtocolMismatch(PROTOCOL))?;
        return Ok(None);
    }
    let peer_name = clean_name(&hello.name);
    let name = hub.config().name;
    let known = hub.paired_with(&secure.peer_key);
    let monitor = hub.config().mode == Mode::Monitor;
    if hello.channel != Channel::Control && (!known || !hub.is_connected()) || hello.channel == Channel::Video && !monitor {
        secure.writer.send(&Welcome::PairingClosed)?;
        return Ok(None);
    }
    if !known || hello.want_pairing {
        // Одновременно проверяем только один код.
        let Ok(mut guard) = hub.pairing.try_lock() else {
            secure.writer.send(&Welcome::PairingClosed)?;
            return Ok(None);
        };
        let Some(code) = hub.peek().code.clone() else {
            secure.writer.send(&Welcome::PairingClosed)?;
            return Ok(None);
        };
        secure.writer.send(&Welcome::PairingRequired { name: name.clone() })?;
        // Кто ушёл, не доказав знание кода, ничего о нём не узнал — такое
        // подключение попыткой не считается.
        if !secure.pair(&code)? {
            guard.failures += 1;
            log::warn!("неудачная попытка сопряжения ({})", guard.failures);
            if guard.failures >= FAILURES_TOTAL {
                hub.ui(|ui| {
                    ui.code = None;
                    ui.error = Some("Слишком много неверных кодов. Сопряжение остановлено.".into());
                });
            } else if guard.failures % FAILURES_PER_CODE == 0 {
                hub.ui(|ui| ui.code = Some(new_code()));
            }
            thread::sleep(Duration::from_secs(1));
            return Ok(None);
        }
        guard.failures = 0;
        log::info!("сопряжение выполнено");
        hub.close_pairing();
    }
    secure.writer.send(&Welcome::Ok { name })?;
    Ok(Some((secure, hello.channel, peer_name)))
}

// ---------------------------------------------------------------- управляемый ПК

fn run_controlled(hub: &Arc<Hub>, epoch: u64) {
    hub.ui(|ui| {
        ui.link = LinkState::Searching;
        ui.error = None;
        ui.code = None;
        ui.found.clear();
    });
    let h = hub.clone();
    thread::spawn(move || search(&h, epoch));

    let mut last_try = Instant::now() - RETRY;
    while current(hub, epoch) {
        let request = hub.connect_request.lock().unwrap().take();
        if let Some(r) = request {
            attempt(hub, &r.address, r.code.as_deref(), true);
            last_try = Instant::now();
            continue;
        }
        let need_code = matches!(hub.peek().link, LinkState::NeedCode { .. });
        if let (Some(peer), false, true) = (hub.config().peer, need_code, last_try.elapsed() >= RETRY) {
            // Адрес мог смениться: сначала тот, что виден в сети сейчас.
            let mut addresses: Vec<String> =
                hub.peek().found.iter().filter(|f| f.key == peer.key).map(|f| f.address.clone()).collect();
            if !peer.address.is_empty() && !addresses.contains(&peer.address) {
                addresses.push(peer.address);
            }
            for address in addresses {
                if attempt(hub, &address, None, false) || hub.connect_request.lock().unwrap().is_some() {
                    break;
                }
            }
            last_try = Instant::now();
        }
        thread::sleep(Duration::from_millis(60));
    }
}

fn with_port(address: &str, port: u16) -> String {
    let address = address.trim();
    if address.parse::<IpAddr>().is_ok_and(|ip| ip.is_ipv6()) {
        format!("[{address}]:{port}")
    } else if address.contains(':') {
        address.to_string()
    } else {
        format!("{address}:{port}")
    }
}

fn dial(address: &str) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "адрес не найден");
    for target in address.to_socket_addrs()? {
        match TcpStream::connect_timeout(&target, Duration::from_secs(3)) {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Одно подключение. `true` — сессия состоялась (и уже закончилась).
fn attempt(hub: &Arc<Hub>, address: &str, code: Option<&str>, manual: bool) -> bool {
    let target = with_port(address, hub.config().port);
    if manual {
        hub.ui(|ui| {
            ui.link = LinkState::Connecting(address.into());
            ui.error = None;
        });
    }
    let (state, error, connected) = match connect(hub, &target, Channel::Control, code) {
        Ok(Connected::Ready(secure, name)) => {
            hub.remember_peer(&name, &secure.peer_key, &target);
            let id = hub.next_id();
            for keep in [keep_bulk, keep_video] {
                let (h, key, t) = (hub.clone(), secure.peer_key.clone(), target.clone());
                thread::spawn(move || keep(&h, id, &t, &key));
            }
            run_control_as(hub, secure, &name, id);
            (LinkState::Searching, None, true)
        }
        Ok(Connected::NeedCode(name)) => (LinkState::NeedCode { address: target, name }, None, false),
        Ok(Connected::WrongCode(name)) => {
            (LinkState::NeedCode { address: target, name }, Some("Код не подошёл. Проверьте цифры на главном ПК.".to_string()), false)
        }
        Ok(Connected::Closed) => (
            LinkState::Searching,
            Some("Главный ПК не принимает новые устройства. Нажмите на нём «Подключить другой ПК».".into()),
            false,
        ),
        Ok(Connected::Version(v)) => {
            (LinkState::Searching, Some(format!("Разные версии программы (протокол {v} и {PROTOCOL}). Обновите оба ПК.")), false)
        }
        Err(e) => {
            log::debug!("нет связи с {target}: {e}");
            let text = manual.then(|| format!("Не удалось подключиться к {address}. Проверьте адрес и брандмауэр на главном ПК."));
            (LinkState::Searching, text, false)
        }
    };
    hub.ui(|ui| {
        ui.link = state;
        if error.is_some() || connected {
            ui.error = error;
        }
    });
    connected
}

enum Connected {
    Ready(Box<Secure>, String),
    NeedCode(String),
    WrongCode(String),
    Closed,
    Version(u16),
}

fn connect(hub: &Hub, target: &str, channel: Channel, code: Option<&str>) -> io::Result<Connected> {
    let mut secure = Secure::establish(dial(target)?, &hub.identity, true)?;
    let trusted = hub.paired_with(&secure.peer_key);
    secure.writer.send(&Hello { protocol: PROTOCOL, channel, name: hub.config().name, want_pairing: !trusted })?;
    let name = match secure.reader.recv()? {
        Welcome::Ok { name } if trusted => return Ok(Connected::Ready(Box::new(secure), clean_name(&name))),
        // Чужой ключ, который не просит код, — не тот, за кого себя выдаёт.
        Welcome::Ok { .. } => return Err(io::Error::other("ключ главного ПК не подтверждён кодом")),
        Welcome::PairingRequired { name } => clean_name(&name),
        Welcome::PairingClosed => return Ok(Connected::Closed),
        Welcome::ProtocolMismatch(v) => return Ok(Connected::Version(v)),
    };
    let Some(code) = code else { return Ok(Connected::NeedCode(name)) };
    if !secure.pair(code)? {
        return Ok(Connected::WrongCode(name));
    }
    match secure.reader.recv()? {
        Welcome::Ok { .. } => Ok(Connected::Ready(Box::new(secure), name)),
        _ => Ok(Connected::Closed),
    }
}

fn session_alive(hub: &Hub, id: u64) -> bool {
    hub.control.lock().unwrap().as_ref().is_some_and(|l| l.id == id)
}

fn wait_session(hub: &Hub, id: u64) {
    let started = Instant::now();
    while !session_alive(hub, id) && started.elapsed() < Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(5));
    }
}

/// Держать канал картинки, пока главный ПК просит быть его монитором.
fn keep_video(hub: &Arc<Hub>, id: u64, target: &str, key: &str) {
    wait_session(hub, id);
    while session_alive(hub, id) {
        if hub.video_wanted.load(Ordering::SeqCst) {
            match connect(hub, target, Channel::Video, None) {
                Ok(Connected::Ready(secure, _)) if secure.peer_key == key => run_video(hub, *secure),
                Ok(_) => log::debug!("канал картинки пока не принят"),
                Err(e) => log::debug!("канал картинки: {e}"),
            }
            thread::sleep(Duration::from_millis(200));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn run_video(hub: &Arc<Hub>, mut secure: Secure) {
    let id = hub.next_id();
    let setup = secure.set_timeouts(Some(VIDEO_TIMEOUT), Some(VIDEO_TIMEOUT)).and_then(|()| secure.socket());
    let (Ok(socket), Some(platform)) = (setup, hub.platform()) else { return };
    secure.reader.set_limit(MAX_VIDEO_MESSAGE);
    if let Some((_, old)) = hub.video.lock().unwrap().replace((id, socket)) {
        let _ = old.shutdown(std::net::Shutdown::Both);
    }
    // Режим могли выключить, пока канал открывался: тогда разрывать было нечего.
    let main = hub.config().role == Some(Role::Main);
    let wanted = if main { hub.config().mode == Mode::Monitor } else { hub.video_wanted.load(Ordering::SeqCst) };
    if wanted && hub.is_connected() {
        platform.video(hub, secure);
    }
    let mut video = hub.video.lock().unwrap();
    if video.as_ref().is_some_and(|(v, _)| *v == id) {
        *video = None;
    }
}

/// Держать канал данных, пока жива управляющая сессия `id`.
fn keep_bulk(hub: &Arc<Hub>, id: u64, target: &str, key: &str) {
    wait_session(hub, id);
    while session_alive(hub, id) {
        match connect(hub, target, Channel::Bulk, None) {
            Ok(Connected::Ready(secure, _)) if secure.peer_key == key => run_bulk(hub, *secure),
            Ok(_) => log::debug!("канал данных пока не принят"),
            Err(e) => log::debug!("канал данных: {e}"),
        }
        thread::sleep(Duration::from_millis(300));
    }
}

// ---------------------------------------------------------------- сессии

fn run_control(hub: &Arc<Hub>, secure: Secure, name: &str) {
    let id = hub.next_id();
    run_control_as(hub, Box::new(secure), name, id);
}

fn run_control_as(hub: &Arc<Hub>, secure: Box<Secure>, name: &str, id: u64) {
    if let Err(e) = control_session(hub, *secure, name, id) {
        log::info!("связь прервана: {e}");
    }
    {
        let mut control = hub.control.lock().unwrap();
        if control.as_ref().is_some_and(|l| l.id != id) {
            return; // нас уже сменила новая сессия
        }
        *control = None;
    }
    hub.drop_bulk();
    hub.drop_video();
    hub.video_wanted.store(false, Ordering::SeqCst);
    let role = hub.config().role;
    hub.ui(|ui| {
        ui.link = if role == Some(Role::Main) { LinkState::Waiting } else { LinkState::Searching };
        ui.remote = None;
        ui.latency_us = None;
        ui.engaged = false;
        ui.monitor.showing = false;
    });
    if let Some(p) = hub.platform() {
        p.input(&Ctl::Leave);
        p.drop_zones(Vec::new());
        p.refresh();
    }
}

fn control_session(hub: &Arc<Hub>, mut secure: Secure, name: &str, id: u64) -> io::Result<()> {
    let is_main = hub.config().role == Some(Role::Main);
    secure.set_timeouts(Some(CONTROL_TIMEOUT), Some(CONTROL_TIMEOUT))?;
    secure.reader.set_limit(MAX_CONTROL_MESSAGE);
    let (tx, rx) = mpsc::channel();
    let link = Link { id, tx: tx.clone(), socket: secure.socket()? };
    if let Some(old) = hub.control.lock().unwrap().replace(link) {
        let _ = old.socket.shutdown(std::net::Shutdown::Both);
    }
    log::info!("второй ПК на связи");
    hub.ui(|ui| {
        ui.link = LinkState::Connected;
        ui.peer_name = name.into();
        ui.error = None;
    });

    let started = Instant::now();
    let socket = secure.socket()?;
    let writer = secure.writer;
    thread::spawn(move || {
        write_control(writer, rx, started);
        let _ = socket.shutdown(std::net::Shutdown::Both);
    });

    if let Some(p) = hub.platform() {
        let _ = tx.send(Ctl::Screens(p.screens()));
    }
    let mut latency = 0u64;
    let mut shown = Instant::now() - Duration::from_secs(5);
    loop {
        let message: Ctl = secure.reader.recv()?;
        match message {
            Ctl::Ping(t) => {
                let _ = tx.send(Ctl::Pong(t));
            }
            Ctl::Pong(t) => {
                let sample = (started.elapsed().as_micros() as u64).saturating_sub(t);
                latency = if latency == 0 { sample } else { (latency * 3 + sample) / 4 };
                if shown.elapsed() > Duration::from_secs(1) {
                    shown = Instant::now();
                    hub.ui(|ui| ui.latency_us = Some(latency));
                }
            }
            Ctl::Screens(d) => {
                if !d.is_sane() {
                    return Err(io::Error::other("некорректные размеры экранов"));
                }
                hub.ui(|ui| ui.remote = Some(d));
                hub.layout_changed();
            }
            Ctl::SendClipboardFiles => {
                if let Some(p) = hub.platform() {
                    p.send_clipboard_files();
                }
            }
            Ctl::Unpair => {
                log::info!("второй ПК отменил сопряжение");
                let h = hub.clone();
                thread::spawn(move || h.unpair(false));
                return Ok(());
            }
            Ctl::Monitor(on) if is_main => {
                // Смена режима перестраивает экраны — не держим сеть.
                let h = hub.clone();
                thread::spawn(move || h.set_mode(if on { Mode::Monitor } else { Mode::Share }));
            }
            // Управлять вводом может только главный ПК.
            _ if is_main => {}
            Ctl::Edges(zones) => {
                if let Some(p) = hub.platform() {
                    p.drop_zones(zones.into_iter().take(64).collect());
                }
            }
            Ctl::Monitor(on) => {
                hub.video_wanted.store(on, Ordering::SeqCst);
                if !on {
                    hub.drop_video();
                }
                hub.ui(|ui| ui.monitor.showing = on);
            }
            Ctl::LockScreen => {
                if let (Some(p), true) = (hub.platform(), hub.config().lock_together) {
                    p.lock_screen();
                }
            }
            input => {
                if let Ctl::Enter { .. } | Ctl::Leave = input {
                    hub.ui(|ui| ui.engaged = input != Ctl::Leave);
                }
                if let Some(p) = hub.platform() {
                    p.input(&input);
                }
            }
        }
    }
}

/// Склеить накопившиеся движения мыши: важна только последняя позиция.
pub fn coalesce(queue: &mut Vec<Ctl>) {
    let mut out: Vec<Ctl> = Vec::with_capacity(queue.len());
    for message in queue.drain(..) {
        match (out.last_mut(), &message) {
            (Some(Ctl::Move { x, y }), Ctl::Move { x: nx, y: ny }) => (*x, *y) = (*nx, *ny),
            (Some(Ctl::MoveRelative { dx, dy }), Ctl::MoveRelative { dx: nx, dy: ny }) => {
                (*dx, *dy) = (dx.saturating_add(*nx), dy.saturating_add(*ny));
            }
            _ => out.push(message),
        }
    }
    *queue = out;
}

fn write_control(mut writer: crate::transport::SecureWriter, rx: Receiver<Ctl>, started: Instant) {
    let mut queue = Vec::new();
    let mut next_ping = Instant::now();
    loop {
        match rx.recv_timeout(next_ping.saturating_duration_since(Instant::now())) {
            Ok(m) => queue.push(m),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        queue.extend(rx.try_iter());
        coalesce(&mut queue);
        if Instant::now() >= next_ping {
            next_ping = Instant::now() + PING_INTERVAL;
            queue.push(Ctl::Ping(started.elapsed().as_micros() as u64));
        }
        if queue.drain(..).try_for_each(|m| writer.queue(&m)).and_then(|()| writer.flush()).is_err() {
            return;
        }
    }
}

fn run_bulk(hub: &Arc<Hub>, mut secure: Secure) {
    let id = hub.next_id();
    let setup = secure.set_timeouts(Some(BULK_TIMEOUT), Some(BULK_TIMEOUT)).and_then(|()| secure.socket());
    let Ok(socket) = setup else { return };
    secure.reader.set_limit(MAX_BULK_MESSAGE);
    let (tx, rx) = mpsc::channel();
    let (jobs, job_rx) = mpsc::channel();
    let link = Link { id, tx: tx.clone(), socket };
    if let Some(old) = hub.bulk.lock().unwrap().replace(link) {
        let _ = old.socket.shutdown(std::net::Shutdown::Both);
        hub.transfers.connection_lost();
    }
    let h = hub.clone();
    thread::spawn(move || transfer::serve(h, job_rx, tx));
    let mut writer = secure.writer;
    thread::spawn(move || {
        loop {
            let message = match rx.recv_timeout(BULK_KEEPALIVE) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => Bulk::KeepAlive,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            if writer.send(&message).is_err() {
                return;
            }
        }
    });

    let error = loop {
        match secure.reader.recv::<Bulk>() {
            Ok(Bulk::Clipboard(packed)) => receive_clipboard(hub, &packed),
            Ok(Bulk::ClipboardFiles { offer }) => {
                if let (Some(p), true) = (hub.platform(), hub.config().sync_clipboard_files) {
                    p.clipboard_files(offer);
                }
            }
            Ok(message) => transfer::handle(hub, message, &jobs),
            Err(e) => break e,
        }
    };
    log::debug!("канал данных закрыт: {error}");
    let mut bulk = hub.bulk.lock().unwrap();
    if bulk.as_ref().is_none_or(|l| l.id == id) {
        *bulk = None;
        drop(bulk);
        hub.transfers.connection_lost();
    }
}

pub fn send_clipboard(hub: &Hub, items: &[ClipItem]) {
    let Ok(raw) = postcard::to_stdvec(items) else { return };
    if raw.len() > MAX_CLIPBOARD {
        log::info!("буфер обмена слишком большой, не отправляю");
        return;
    }
    hub.send_bulk(Bulk::Clipboard(lz4_flex::block::compress_prepend_size(&raw)));
}

fn receive_clipboard(hub: &Hub, packed: &[u8]) {
    let Some(platform) = hub.platform() else { return };
    // Размер заявлен отправителем — проверяем до выделения памяти.
    let size = packed.first_chunk::<4>().map_or(usize::MAX, |b| u32::from_le_bytes(*b) as usize);
    if size > MAX_CLIPBOARD || !hub.config().sync_clipboard {
        return;
    }
    match lz4_flex::block::decompress_size_prepended(packed).map(|raw| postcard::from_bytes(&raw)) {
        Ok(Ok(items)) => platform.clipboard(items),
        _ => log::warn!("повреждённые данные буфера обмена"),
    }
}

// ---------------------------------------------------------------- поиск в сети

const PROBE: &[u8] = b"KVMS2?";
const ANSWER: &[u8] = b"KVMS2!";

#[derive(Serialize, Deserialize)]
struct Beacon {
    name: String,
    port: u16,
    key: String,
}

fn answer_probes(hub: &Hub, epoch: u64, port: u16) {
    let socket = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)) {
        Ok(s) => s,
        Err(e) => return log::warn!("автопоиск недоступен: {e}"),
    };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(500)));
    let mut buffer = [0u8; 64];
    while current(hub, epoch) {
        let Ok((n, from)) = socket.recv_from(&mut buffer) else { continue };
        if &buffer[..n] != PROBE {
            continue;
        }
        let beacon = Beacon { name: hub.config().name, port, key: hub.identity.id() };
        if let Ok(body) = postcard::to_stdvec(&beacon) {
            let _ = socket.send_to(&[ANSWER, &body].concat(), from);
        }
    }
}

fn broadcast_targets(port: u16) -> HashSet<SocketAddr> {
    let mut targets = HashSet::from([SocketAddr::from((Ipv4Addr::BROADCAST, port)), SocketAddr::from((Ipv4Addr::LOCALHOST, port))]);
    for interface in if_addrs::get_if_addrs().unwrap_or_default() {
        if let if_addrs::IfAddr::V4(v4) = interface.addr
            && let Some(broadcast) = v4.broadcast
        {
            targets.insert((broadcast, port).into());
        }
    }
    targets
}

fn search(hub: &Hub, epoch: u64) {
    let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else { return };
    let _ = socket.set_broadcast(true);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(250)));
    let mut buffer = [0u8; 1024];
    let mut next = Instant::now();
    while current(hub, epoch) {
        if hub.is_connected() {
            thread::sleep(Duration::from_millis(500));
            continue;
        }
        if Instant::now() >= next {
            next = Instant::now() + Duration::from_millis(1500);
            for target in broadcast_targets(hub.config().port) {
                let _ = socket.send_to(PROBE, target);
            }
            if hub.peek().found.iter().any(|f| f.seen.elapsed() > Duration::from_secs(6)) {
                hub.ui(|ui| ui.found.retain(|f| f.seen.elapsed() <= Duration::from_secs(6)));
            }
        }
        let Ok((n, from)) = socket.recv_from(&mut buffer) else { continue };
        let Some(beacon) = buffer[..n].strip_prefix(ANSWER).and_then(|b| postcard::from_bytes::<Beacon>(b).ok()) else {
            continue;
        };
        if beacon.key == hub.identity.id() {
            continue;
        }
        let found = Found {
            name: clean_name(&beacon.name),
            address: SocketAddr::new(from.ip(), beacon.port).to_string(),
            key: beacon.key,
            seen: Instant::now(),
        };
        let mut ui = hub.peek();
        if let Some(old) = ui.found.iter_mut().find(|f| f.key == found.key) {
            // Один ПК может ответить через несколько сетей: держим первый адрес,
            // пока он отвечает.
            if old.address == found.address || old.seen.elapsed() > Duration::from_secs(4) {
                *old = found;
            }
        } else if ui.found.len() < 32 {
            drop(ui);
            hub.ui(|ui| ui.found.push(found));
        }
    }
}

/// Адреса этого ПК для показа пользователю.
pub fn local_addresses() -> Vec<String> {
    let mut list: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) if !a.ip.is_loopback() && !a.ip.is_link_local() => Some(a.ip),
            _ => None,
        })
        .collect();
    // Домашние сети первыми, виртуальные адаптеры (172.16/12) последними.
    list.sort_by_key(|ip| (!matches!(ip.octets(), [192, 168, ..]), !matches!(ip.octets(), [10, ..]), *ip));
    let home = |ip: &Ipv4Addr| matches!(ip.octets(), [192, 168, ..] | [10, ..]);
    if list.iter().any(home) {
        list.retain(home); // адреса WSL и виртуальных машин только запутают
    }
    list.into_iter().map(|ip| ip.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_moves_are_merged_but_order_is_kept() {
        let m = |x| Ctl::Move { x, y: 0 };
        let click = Ctl::Button { button: crate::proto::Button::Left, down: true };
        let mut q = vec![m(1), m(2), click.clone(), m(3), m(4)];
        coalesce(&mut q);
        assert_eq!(q, vec![m(2), click, m(4)]);
        let mut q = vec![Ctl::MoveRelative { dx: 1, dy: 2 }, Ctl::MoveRelative { dx: 3, dy: -5 }];
        coalesce(&mut q);
        assert_eq!(q, vec![Ctl::MoveRelative { dx: 4, dy: -3 }]);
    }

    #[test]
    fn addresses() {
        assert_eq!(with_port("192.168.1.5", 5555), "192.168.1.5:5555");
        assert_eq!(with_port("192.168.1.5:6000", 5555), "192.168.1.5:6000");
        assert_eq!(with_port("fe80::1", 5555), "[fe80::1]:5555");
        assert_eq!(with_port("PC-2", 5555), "PC-2:5555");
    }
}
