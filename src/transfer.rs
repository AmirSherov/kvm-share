//! Передача файлов и папок.
//!
//! Отправитель только объявляет «предложение», а получатель сам запрашивает
//! описание и куски файлов. Отсюда бесплатно получаются: ограничение объёма
//! в пути, отмена, докачка после обрыва и вставка из буфера обмена, где
//! содержимое нужно лишь в момент Ctrl+V.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, FileTimes};
use std::io::{self, Write};
use std::os::windows::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::hub::{Hub, TransferState, TransferView};
use crate::proto::{Bulk, CHUNK, Entry};

/// Запросов в пути: 32 × 256 КБ хватает, чтобы загрузить гигабитную сеть.
const WINDOW: usize = 32;
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(180);
const RECONNECT_WAIT: Duration = Duration::from_secs(90);
const MAX_ENTRIES: usize = 300_000;
const HISTORY: usize = 50;
/// Сколько последних «скопированных в буфер» наборов ещё можно вставить.
const CLIPBOARD_OFFERS: usize = 3;

pub struct Offer {
    roots: Vec<PathBuf>,
    clipboard: bool,
    files: OnceLock<Vec<PathBuf>>,
    sent: AtomicU64,
}

enum Reply {
    Manifest(Result<Vec<Entry>, String>),
    Data(Result<Vec<u8>, String>),
}

#[derive(Default)]
pub struct Transfers {
    offers: Mutex<HashMap<u64, Arc<Offer>>>,
    pending: Mutex<HashMap<u64, Sender<Reply>>>,
    cancelled: Mutex<HashMap<u64, Arc<AtomicBool>>>,
}

/// Причина, по которой ответа не будет.
#[derive(Debug, PartialEq)]
pub enum Failure {
    Disconnected,
    Refused(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Disconnected => f.write_str("связь прервана"),
            Failure::Refused(e) => f.write_str(e),
        }
    }
}

fn request(hub: &Hub, build: impl FnOnce(u64) -> Bulk) -> Result<Receiver<Reply>, Failure> {
    let id = hub.next_id();
    let (tx, rx) = mpsc::channel();
    hub.transfers.pending.lock().unwrap().insert(id, tx);
    if hub.send_bulk(build(id)) {
        Ok(rx)
    } else {
        hub.transfers.pending.lock().unwrap().remove(&id);
        Err(Failure::Disconnected)
    }
}

fn wait(rx: &Receiver<Reply>, timeout: Duration, cancel: Option<&AtomicBool>) -> Result<Reply, Failure> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(Failure::Refused("отменено".into()));
        }
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(reply) => return Ok(reply),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Failure::Disconnected),
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() > deadline => return Err(Failure::Disconnected),
            Err(_) => {}
        }
    }
}

pub fn fetch_manifest(hub: &Hub, offer: u64, cancel: Option<&AtomicBool>) -> Result<Vec<Entry>, Failure> {
    let rx = request(hub, |request| Bulk::GetManifest { request, offer })?;
    match wait(&rx, MANIFEST_TIMEOUT, cancel)? {
        Reply::Manifest(result) => result.map_err(Failure::Refused),
        Reply::Data(_) => Err(Failure::Refused("неожиданный ответ".into())),
    }
}

fn fetch_range(hub: &Hub, offer: u64, index: u32, offset: u64, len: u32) -> Result<Receiver<Reply>, Failure> {
    request(hub, |request| Bulk::Read { request, offer, index, offset, len })
}

fn data(reply: Reply, len: u32) -> Result<Vec<u8>, Failure> {
    match reply {
        Reply::Data(Ok(d)) if d.len() == len as usize => Ok(d),
        Reply::Data(Ok(_)) => Err(Failure::Refused("файл изменился во время передачи".into())),
        Reply::Data(Err(e)) => Err(Failure::Refused(e)),
        Reply::Manifest(_) => Err(Failure::Refused("неожиданный ответ".into())),
    }
}

// ---------------------------------------------------------------- отправка

impl Transfers {
    fn add_offer(&self, id: u64, roots: Vec<PathBuf>, clipboard: bool) {
        let mut offers = self.offers.lock().unwrap();
        if clipboard {
            let mut old: Vec<u64> = offers.iter().filter(|(_, o)| o.clipboard).map(|(id, _)| *id).collect();
            old.sort_unstable();
            for id in old.iter().rev().skip(CLIPBOARD_OFFERS - 1) {
                offers.remove(id);
            }
        }
        offers.insert(id, Arc::new(Offer { roots, clipboard, files: OnceLock::new(), sent: AtomicU64::new(0) }));
    }

    /// Соединение потеряно: будим всех, кто ждёт ответа.
    pub fn connection_lost(&self) {
        self.pending.lock().unwrap().clear();
    }
}

fn title_of(paths: &[PathBuf]) -> String {
    let first = paths.first().map(|p| root_name(p)).unwrap_or_default();
    match paths.len() {
        0 | 1 => first,
        n => format!("{first} и ещё {}", n - 1),
    }
}

/// Отправить файлы и папки в загрузки второго ПК.
pub fn push(hub: &Arc<Hub>, paths: Vec<PathBuf>) {
    let paths: Vec<PathBuf> = paths.into_iter().filter(|p| p.exists()).collect();
    if paths.is_empty() {
        return;
    }
    if !hub.is_connected() {
        hub.notify("Файлы не отправлены", "Второй ПК не на связи");
        return;
    }
    let (id, title) = (hub.next_id(), title_of(&paths));
    hub.transfers.add_offer(id, paths, false);
    add_view(hub, id, false, &title);
    if !hub.send_bulk(Bulk::Push { offer: id, title }) {
        finish(hub, id, false, TransferState::Failed("нет связи".into()));
    }
}

/// Объявить, что в буфере обмена лежат файлы.
pub fn offer_clipboard(hub: &Hub, paths: Vec<PathBuf>) {
    let id = hub.next_id();
    hub.transfers.add_offer(id, paths, true);
    hub.send_bulk(Bulk::ClipboardFiles { offer: id });
}

fn root_name(path: &Path) -> String {
    match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        // Корень диска: `E:\` → «E».
        None => path.to_string_lossy().chars().filter(|c| c.is_alphanumeric()).collect(),
    }
}

fn walk(roots: &[PathBuf]) -> Result<(Vec<Entry>, Vec<PathBuf>), String> {
    let mut entries = Vec::new();
    let mut files = Vec::new();
    let mut stack: Vec<(PathBuf, String)> = roots.iter().rev().map(|r| (r.clone(), root_name(r))).collect();
    while let Some((path, name)) = stack.pop() {
        // Ссылки не раскрываем: иначе можно уйти в бесконечный цикл.
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) if !m.file_type().is_symlink() => m,
            Ok(_) => continue,
            Err(e) => {
                log::warn!("пропускаю файл при отправке: {e}");
                continue;
            }
        };
        if entries.len() >= MAX_ENTRIES {
            return Err(format!("слишком много файлов (больше {MAX_ENTRIES})"));
        }
        let dir = meta.is_dir();
        entries.push(Entry {
            path: name.clone(),
            dir,
            size: if dir { 0 } else { meta.len() },
            mtime: meta.last_write_time(),
        });
        if dir {
            let mut children: Vec<_> = match fs::read_dir(&path) {
                Ok(list) => list.flatten().map(|e| (e.path(), format!("{name}/{}", e.file_name().to_string_lossy()))).collect(),
                Err(e) => {
                    log::warn!("нет доступа к папке при отправке: {e}");
                    Vec::new()
                }
            };
            children.sort_by(|a, b| b.1.cmp(&a.1));
            stack.extend(children);
        }
        files.push(path);
    }
    Ok((entries, files))
}

/// Поток, читающий файлы по запросам второго ПК.
pub fn serve(hub: Arc<Hub>, jobs: Receiver<Bulk>, reply: Sender<Bulk>) {
    let mut open: Option<(u64, u32, File)> = None;
    for job in jobs {
        match job {
            Bulk::GetManifest { request, offer } => {
                let offer = hub.transfers.offers.lock().unwrap().get(&offer).cloned();
                let reply = reply.clone();
                // Большая папка обходится долго — не задерживаем другие запросы.
                thread::spawn(move || {
                    let result = match offer {
                        Some(offer) => walk(&offer.roots).map(|(entries, files)| {
                            let _ = offer.files.set(files);
                            entries
                        }),
                        None => Err("эти файлы больше недоступны — скопируйте их заново".into()),
                    };
                    let _ = reply.send(Bulk::Manifest { request, result });
                });
            }
            Bulk::Read { request, offer: id, index, offset, len } => {
                let result = read_chunk(&hub, &mut open, id, index, offset, len.min(CHUNK));
                if let Ok(d) = &result {
                    progress_sent(&hub, id, d.len() as u64);
                }
                if reply.send(Bulk::Data { request, result }).is_err() {
                    return;
                }
            }
            _ => {}
        }
    }
}

fn read_chunk(
    hub: &Hub,
    open: &mut Option<(u64, u32, File)>,
    id: u64,
    index: u32,
    offset: u64,
    len: u32,
) -> Result<Vec<u8>, String> {
    if !matches!(open, Some((o, i, _)) if *o == id && *i == index) {
        let offer = hub.transfers.offers.lock().unwrap().get(&id).cloned().ok_or("передача отменена")?;
        let path = offer.files.get().and_then(|f| f.get(index as usize)).ok_or("нет такого файла")?;
        *open = Some((id, index, File::open(path).map_err(|e| e.to_string())?));
    }
    let Some((_, _, file)) = open else { return Err("файл не открыт".into()) };
    let mut buffer = vec![0u8; len as usize];
    let mut filled = 0;
    while filled < buffer.len() {
        match file.seek_read(&mut buffer[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    buffer.truncate(filled);
    Ok(buffer)
}

fn progress_sent(hub: &Hub, id: u64, bytes: u64) {
    let Some(offer) = hub.transfers.offers.lock().unwrap().get(&id).cloned() else { return };
    if offer.clipboard {
        return;
    }
    let sent = offer.sent.fetch_add(bytes, Ordering::Relaxed) + bytes;
    // Окно обновляем примерно раз в 4 МБ, а не на каждый кусок.
    if sent / (4 << 20) != (sent - bytes) / (4 << 20) || sent == bytes {
        set_view(hub, id, false, |v| {
            v.done = sent;
            v.state = TransferState::Active;
        });
    }
}

// ---------------------------------------------------------------- сообщения

/// Обработать сообщение канала данных. Не блокируется.
pub fn handle(hub: &Arc<Hub>, message: Bulk, jobs: &Sender<Bulk>) {
    match message {
        Bulk::GetManifest { .. } | Bulk::Read { .. } => {
            let _ = jobs.send(message);
        }
        Bulk::Manifest { request, result } => deliver(hub, request, Reply::Manifest(result)),
        Bulk::Data { request, result } => deliver(hub, request, Reply::Data(result)),
        Bulk::Push { offer, title } => {
            let hub = hub.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            hub.transfers.cancelled.lock().unwrap().insert(offer, cancel.clone());
            add_view(&hub, offer, true, &title);
            thread::spawn(move || {
                receive(&hub, offer, &title, &cancel);
                hub.transfers.cancelled.lock().unwrap().remove(&offer);
            });
        }
        Bulk::Finished { offer, error } => {
            hub.transfers.offers.lock().unwrap().remove(&offer);
            finish(hub, offer, false, error.map_or(TransferState::Done, TransferState::Failed));
        }
        Bulk::Cancel { offer } => {
            if let Some(flag) = hub.transfers.cancelled.lock().unwrap().get(&offer) {
                flag.store(true, Ordering::Relaxed);
            }
        }
        Bulk::Clipboard(_) | Bulk::ClipboardFiles { .. } | Bulk::KeepAlive => {}
    }
}

fn deliver(hub: &Hub, request: u64, reply: Reply) {
    if let Some(tx) = hub.transfers.pending.lock().unwrap().remove(&request) {
        let _ = tx.send(reply);
    }
}

/// Отмена по кнопке в окне.
pub fn cancel(hub: &Hub, id: u64, incoming: bool) {
    if incoming {
        if let Some(flag) = hub.transfers.cancelled.lock().unwrap().get(&id) {
            flag.store(true, Ordering::Relaxed);
        }
    } else {
        hub.transfers.offers.lock().unwrap().remove(&id);
        hub.send_bulk(Bulk::Cancel { offer: id });
        finish(hub, id, false, TransferState::Cancelled);
    }
}

// ---------------------------------------------------------------- приём

/// Превратить путь с другого ПК в безопасный относительный путь.
pub fn safe_path(path: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in path.split('/') {
        let bad_char = |c: char| c.is_control() || "<>:\"|?*\\".contains(c);
        if part.is_empty() || part.ends_with(['.', ' ']) || part.contains(bad_char) || part.len() > 1000 {
            return None;
        }
        let stem = part.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        let numbered = |prefix: &str| {
            stem.strip_prefix(prefix).is_some_and(|n| n.chars().count() == 1 && n.chars().all(|c| "123456789¹²³".contains(c)))
        };
        if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str()) || numbered("COM") || numbered("LPT") {
            return None;
        }
        out.push(part);
    }
    Some(out)
}

/// Свободное имя: `отчёт.txt` → `отчёт (2).txt`.
fn free_name(base: &Path, name: &str, dir: bool, taken: &HashSet<String>) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 && !dir => name.split_at(i),
        _ => (name, ""),
    };
    (1..)
        .map(|n| if n == 1 { name.to_string() } else { format!("{stem} ({n}){ext}") })
        .find(|c| !base.join(c).exists() && !taken.contains(&c.to_lowercase()))
        .expect("бесконечный перебор имён")
}

fn receive(hub: &Arc<Hub>, offer: u64, title: &str, cancel: &AtomicBool) {
    let base = hub.config().downloads();
    let outcome = receive_into(hub, offer, &base, cancel);
    let (state, error) = match outcome {
        Ok((0, first)) => {
            set_view(hub, offer, true, |v| v.path = first);
            hub.notify("Файлы получены", title);
            (TransferState::Done, None)
        }
        Ok((skipped, first)) => {
            set_view(hub, offer, true, |v| v.path = first);
            let text = format!("не удалось получить файлов: {skipped}");
            (TransferState::Failed(text.clone()), Some(text))
        }
        Err(_) if cancel.load(Ordering::Relaxed) => (TransferState::Cancelled, Some("отменено получателем".into())),
        Err(e) => (TransferState::Failed(e.clone()), Some(e)),
    };
    if let Some(e) = &error {
        log::warn!("приём файлов: {e}");
        if state != TransferState::Cancelled {
            hub.notify("Файлы получены не полностью", e);
        }
    }
    hub.send_bulk(Bulk::Finished { offer, error });
    finish(hub, offer, true, state);
}

fn free_space(path: &Path) -> Option<u64> {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::core::HSTRING;
    let mut free = 0u64;
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(path.as_os_str()), Some(&mut free), None, None) }.ok()?;
    Some(free)
}

/// Возвращает число пропущенных файлов и путь к первому полученному.
fn receive_into(hub: &Arc<Hub>, offer: u64, base: &Path, cancel: &AtomicBool) -> Result<(usize, Option<PathBuf>), String> {
    let entries = fetch_manifest(hub, offer, Some(cancel)).map_err(|e| e.to_string())?;
    let total = entries.iter().fold(0u64, |a, e| a.saturating_add(e.size));
    fs::create_dir_all(base).map_err(|e| format!("папка загрузок недоступна: {e}"))?;
    if free_space(base).is_some_and(|free| free < total) {
        return Err("не хватает места на диске".into());
    }
    set_view(hub, offer, true, |v| {
        v.total = total;
        v.state = TransferState::Active;
        v.started = Instant::now();
    });

    // Верхний уровень переименовываем, чтобы ничего не затереть.
    let mut names: HashMap<&str, String> = HashMap::new();
    let mut taken = HashSet::new();
    let mut skipped = 0;
    let mut first = None;
    let mut fetch = Fetch { hub, offer, entries: &entries, next: (0, 0), inflight: VecDeque::new() };
    let mut done = 0u64;
    let mut shown = Instant::now();

    for (index, entry) in entries.iter().enumerate() {
        let root = entry.path.split('/').next().unwrap_or("");
        let target = safe_path(&entry.path).map(|_| {
            let name = names.entry(root).or_insert_with(|| {
                let name = free_name(base, root, entry.dir && !entry.path.contains('/'), &taken);
                taken.insert(name.to_lowercase());
                name
            });
            let mut path = base.join(name);
            path.extend(entry.path.split('/').skip(1));
            path
        });
        let Some(target) = target else {
            log::warn!("недопустимое имя файла, пропускаю");
            skipped += 1;
            fetch.skip(index);
            continue;
        };
        first.get_or_insert_with(|| target.clone());
        if entry.dir {
            fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            continue;
        }
        let mut on_bytes = |n: u64| {
            done += n;
            if shown.elapsed() > Duration::from_millis(100) {
                shown = Instant::now();
                set_view(hub, offer, true, |v| {
                    v.done = done;
                    v.state = TransferState::Active;
                });
            }
        };
        match fetch.file(index, &target, cancel, &mut on_bytes) {
            Ok(()) => {}
            Err(Failure::Refused(e)) if !cancel.load(Ordering::Relaxed) => {
                log::warn!("файл не получен: {e}");
                skipped += 1;
                fetch.skip(index);
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    set_view(hub, offer, true, |v| v.done = done);
    Ok((skipped, first))
}

/// Конвейер запросов: следующие файлы запрашиваются, пока пишется текущий.
struct Fetch<'a> {
    hub: &'a Hub,
    offer: u64,
    entries: &'a [Entry],
    next: (usize, u64),
    inflight: VecDeque<(usize, u32, Receiver<Reply>)>,
}

impl Fetch<'_> {
    fn top_up(&mut self) -> Result<(), Failure> {
        while self.inflight.len() < WINDOW {
            let (index, offset) = self.next;
            let Some(entry) = self.entries.get(index) else { return Ok(()) };
            if entry.dir || offset >= entry.size {
                self.next = (index + 1, 0);
                continue;
            }
            let len = (entry.size - offset).min(CHUNK as u64) as u32;
            let rx = fetch_range(self.hub, self.offer, index as u32, offset, len)?;
            self.inflight.push_back((index, len, rx));
            self.next = (index, offset + len as u64);
        }
        Ok(())
    }

    /// Забыть всё, что запрошено для файла `index`.
    fn skip(&mut self, index: usize) {
        self.inflight.retain(|(i, _, _)| *i != index);
        if self.next.0 == index {
            self.next = (index + 1, 0);
        }
    }

    fn file(&mut self, index: usize, target: &Path, cancel: &AtomicBool, on_bytes: &mut dyn FnMut(u64)) -> Result<(), Failure> {
        let io_error = |e: io::Error| Failure::Refused(e.to_string());
        let mut part = target.as_os_str().to_owned();
        part.push(".kvmpart");
        let part = PathBuf::from(part);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(io_error)?;
        }
        let mut file = File::create(&part).map_err(io_error)?;
        let result = self.content(index, &mut file, cancel, on_bytes).and_then(|()| {
            let mtime = self.entries[index].mtime;
            if let Some(t) = from_filetime(mtime) {
                let _ = file.set_times(FileTimes::new().set_modified(t));
            }
            drop(file);
            fs::rename(&part, target).map_err(io_error)
        });
        if result.is_err() {
            let _ = fs::remove_file(&part);
        }
        result
    }

    fn content(&mut self, index: usize, file: &mut File, cancel: &AtomicBool, on_bytes: &mut dyn FnMut(u64)) -> Result<(), Failure> {
        let size = self.entries[index].size;
        let mut offset = 0;
        while offset < size {
            let step = self.top_up().and_then(|()| {
                let (i, len, rx) = self.inflight.pop_front().ok_or(Failure::Disconnected)?;
                debug_assert_eq!(i, index);
                data(wait(&rx, REPLY_TIMEOUT, Some(cancel))?, len)
            });
            match step {
                Ok(bytes) => {
                    file.write_all(&bytes).map_err(|e| Failure::Refused(e.to_string()))?;
                    offset += bytes.len() as u64;
                    on_bytes(bytes.len() as u64);
                }
                Err(Failure::Disconnected) => {
                    // Продолжим с того же места, когда связь вернётся.
                    self.inflight.clear();
                    self.next = (index, offset);
                    self.wait_link(cancel)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn wait_link(&self, cancel: &AtomicBool) -> Result<(), Failure> {
        set_view(self.hub, self.offer, true, |v| v.state = TransferState::Reconnecting);
        let deadline = Instant::now() + RECONNECT_WAIT;
        while Instant::now() < deadline && !self.hub.is_stopping() {
            if cancel.load(Ordering::Relaxed) {
                return Err(Failure::Refused("отменено".into()));
            }
            thread::sleep(Duration::from_millis(200));
            if self.hub.bulk.lock().unwrap().is_some() {
                return Ok(());
            }
        }
        Err(Failure::Disconnected)
    }
}

const FILETIME_UNIX: u64 = 116_444_736_000_000_000;

fn from_filetime(t: u64) -> Option<SystemTime> {
    let ticks = t.checked_sub(FILETIME_UNIX)?;
    UNIX_EPOCH.checked_add(Duration::new(ticks / 10_000_000, (ticks % 10_000_000) as u32 * 100))
}

/// Последовательное чтение файла второго ПК с упреждением — для вставки
/// из буфера обмена.
pub struct RangeReader {
    hub: Arc<Hub>,
    offer: u64,
    index: u32,
    pub size: u64,
    pub pos: u64,
    ahead: u64,
    inflight: VecDeque<(u32, Receiver<Reply>)>,
    buffer: Vec<u8>,
    buffer_at: u64,
}

impl RangeReader {
    pub fn new(hub: Arc<Hub>, offer: u64, index: u32, size: u64) -> Self {
        Self { hub, offer, index, size, pos: 0, ahead: 0, inflight: VecDeque::new(), buffer: Vec::new(), buffer_at: 0 }
    }

    pub fn seek(&mut self, pos: u64) {
        self.pos = pos;
    }

    pub fn read(&mut self, out: &mut [u8]) -> Result<usize, Failure> {
        let mut filled = 0;
        while filled < out.len() && self.pos < self.size {
            let end = self.buffer_at + self.buffer.len() as u64;
            if (self.buffer_at..end).contains(&self.pos) {
                let from = (self.pos - self.buffer_at) as usize;
                let n = (self.buffer.len() - from).min(out.len() - filled);
                out[filled..filled + n].copy_from_slice(&self.buffer[from..from + n]);
                filled += n;
                self.pos += n as u64;
                continue;
            }
            if self.pos != end || (self.inflight.is_empty() && self.ahead != self.pos) {
                // Прыжок по файлу — упреждающие запросы больше не нужны.
                self.inflight.clear();
                self.ahead = self.pos;
            }
            while self.inflight.len() < WINDOW / 2 && self.ahead < self.size {
                let len = (self.size - self.ahead).min(CHUNK as u64) as u32;
                self.inflight.push_back((len, fetch_range(&self.hub, self.offer, self.index, self.ahead, len)?));
                self.ahead += len as u64;
            }
            let Some((len, rx)) = self.inflight.pop_front() else { break };
            self.buffer = data(wait(&rx, REPLY_TIMEOUT, None)?, len)?;
            self.buffer_at = self.pos;
        }
        Ok(filled)
    }
}

// ---------------------------------------------------------------- список в окне

fn add_view(hub: &Hub, id: u64, incoming: bool, title: &str) {
    let view = TransferView {
        id,
        incoming,
        title: title.chars().take(200).collect(),
        total: 0,
        done: 0,
        state: TransferState::Waiting,
        started: Instant::now(),
        finished: None,
        path: None,
    };
    hub.ui(|ui| {
        ui.transfers.insert(0, view);
        ui.transfers.truncate(HISTORY);
    });
}

fn set_view(hub: &Hub, id: u64, incoming: bool, change: impl FnOnce(&mut TransferView)) {
    hub.ui(|ui| {
        if let Some(v) = ui.transfers.iter_mut().find(|v| v.id == id && v.incoming == incoming) {
            change(v);
        }
    });
}

fn finish(hub: &Hub, id: u64, incoming: bool, state: TransferState) {
    set_view(hub, id, incoming, |v| {
        if v.is_running() {
            if state == TransferState::Done {
                v.total = v.total.max(v.done);
            }
            v.state = state;
            v.finished = Some(Instant::now());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dangerous_paths_are_refused() {
        for bad in ["../x", "a/../../x", "/etc", "C:/x", "a\\b", "a/", "", "nul", "COM1.txt", "x:stream", "a.", "b ", "CON .txt"] {
            assert!(safe_path(bad).is_none(), "{bad:?}");
        }
        for good in ["отчёт.docx", "папка/файл (1).txt", ".gitignore", "COM10", "console/a"] {
            assert!(safe_path(good).is_some(), "{good:?}");
        }
    }

    #[test]
    fn names_do_not_clash() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "").unwrap();
        fs::create_dir(dir.path().join("v1.2")).unwrap();
        let none = HashSet::new();
        assert_eq!(free_name(dir.path(), "a.txt", false, &none), "a (2).txt");
        assert_eq!(free_name(dir.path(), "v1.2", true, &none), "v1.2 (2)");
        assert_eq!(free_name(dir.path(), "b", false, &HashSet::from(["b".into()])), "b (2)");
    }
}
