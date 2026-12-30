//! Сквозные проверки: два узла в одном процессе общаются по localhost.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kvm_share::config::{Config, Mode, Role};
use kvm_share::geometry::{Desktop, Monitor, Rect};
use kvm_share::hub::{ConnectRequest, Hub, LinkState, Platform, TransferState};
use kvm_share::proto::{ClipItem, Ctl, Video, VideoReply};
use kvm_share::transfer::{self, RangeReader};
use kvm_share::transport::{Identity, Secure};
use kvm_share::{net, proto};

#[derive(Default)]
struct Seen {
    input: Vec<Ctl>,
    clipboard: Vec<ClipItem>,
    offers: Vec<u64>,
    frames: Vec<usize>,
    video_open: bool,
}

struct Fake(Arc<Mutex<Seen>>);

impl Platform for Fake {
    fn screens(&self) -> Desktop {
        Desktop { monitors: vec![Monitor { rect: Rect::new(0, 0, 1920, 1080), scale: 100, primary: true }] }
    }
    fn input(&self, m: &Ctl) {
        self.0.lock().unwrap().input.push(m.clone());
    }
    fn refresh(&self) {}
    fn clipboard(&self, items: Vec<ClipItem>) {
        self.0.lock().unwrap().clipboard = items;
    }
    fn clipboard_files(&self, offer: u64) {
        self.0.lock().unwrap().offers.push(offer);
    }
    fn send_clipboard_files(&self) {}
    fn drop_zones(&self, _: Vec<Rect>) {}
    fn lock_screen(&self) {}
    fn notify(&self, _: &str, _: &str) {}
    /// Вместо захвата экрана: главный шлёт кадры, второй подтверждает каждый.
    fn video(&self, hub: &Arc<Hub>, mut secure: Secure) {
        self.0.lock().unwrap().video_open = true;
        if hub.config().role == Some(Role::Main) {
            let mut id = 0;
            loop {
                id += 1;
                let data = vec![id as u8; id as usize % 7 * 100_000];
                if secure.writer.send(&Video::Frame { id, data }).is_err() || !matches!(secure.reader.recv(), Ok(VideoReply::Shown(i)) if i == id) {
                    break;
                }
            }
        } else {
            while let Ok(Video::Frame { id, data }) = secure.reader.recv::<Video>() {
                assert!(data.iter().all(|b| *b == id as u8));
                self.0.lock().unwrap().frames.push(data.len());
                if secure.writer.send(&VideoReply::Shown(id)).is_err() {
                    break;
                }
            }
        }
        self.0.lock().unwrap().video_open = false;
    }
    fn remove_monitor(&self) {}
}

struct Node {
    hub: Arc<Hub>,
    seen: Arc<Mutex<Seen>>,
    dir: tempfile::TempDir,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.hub.stop();
    }
}

fn node(role: Role, port: u16) -> Node {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { role: Some(role), port, download_dir: Some(dir.path().join("in")), ..Config::default() };
    let hub = Hub::new(dir.path().join("cfg"), config, Identity::generate().unwrap());
    let seen = Arc::new(Mutex::new(Seen::default()));
    hub.set_platform(Box::new(Fake(seen.clone())));
    net::start(&hub);
    Node { hub, seen, dir }
}

fn until(what: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < Duration::from_secs(20), "не дождались: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    // Свой диапазон для каждого запуска, чтобы параллельные прогоны не мешали.
    20000 + (std::process::id() % 2000) as u16 * 10 + NEXT.fetch_add(1, Ordering::Relaxed)
}

fn connect(b: &Node, port: u16, code: &str) {
    *b.hub.connect_request.lock().unwrap() =
        Some(ConnectRequest { address: format!("127.0.0.1:{port}"), code: Some(code.into()) });
}

fn paired() -> (Node, Node, u16) {
    let port = port();
    let a = node(Role::Main, port);
    let b = node(Role::Controlled, port);
    until("главный ПК слушает", || a.hub.peek().link == LinkState::Waiting);
    let code = a.hub.peek().code.clone().unwrap();
    connect(&b, port, &code);
    ready(&a, &b);
    (a, b, port)
}

fn ready(a: &Node, b: &Node) {
    until("оба канала", || {
        [a, b].iter().all(|n| n.hub.is_connected() && n.hub.bulk.lock().unwrap().is_some() && n.hub.peek().remote.is_some())
    });
}

fn wrong(code: &str) -> String {
    format!("{:06}", (code.parse::<u32>().unwrap() + 1) % 1_000_000)
}

#[test]
fn pairing_needs_the_right_code() {
    let port = port();
    let a = node(Role::Main, port);
    let b = node(Role::Controlled, port);
    until("главный ПК слушает", || a.hub.peek().link == LinkState::Waiting);
    until("автопоиск нашёл главный ПК", || b.hub.peek().found.iter().any(|f| f.key == a.hub.identity.id()));
    let code = a.hub.peek().code.clone().unwrap();

    connect(&b, port, &wrong(&code));
    until("отказ", || matches!(b.hub.peek().link, LinkState::NeedCode { .. }) && b.hub.peek().error.is_some());
    assert!(!a.hub.is_connected() && a.hub.config().peer.is_none());

    // Главный ПК держит паузу после неверного кода, поэтому повторяем.
    until("сопряжение", || {
        if !b.hub.is_connected() && !matches!(b.hub.peek().link, LinkState::Connecting(_)) {
            connect(&b, port, &code);
            thread::sleep(Duration::from_millis(200));
        }
        b.hub.is_connected()
    });
    ready(&a, &b);
    assert!(a.hub.paired_with(&b.hub.identity.id()) && b.hub.paired_with(&a.hub.identity.id()));
    assert!(a.hub.peek().code.is_none(), "код одноразовый");

    // Посторонний ПК больше не может подключиться.
    let c = node(Role::Controlled, port);
    connect(&c, port, &code);
    until("отказ постороннему", || c.hub.peek().error.is_some());
    assert!(!c.hub.is_connected() && a.hub.is_connected());
}

#[test]
fn looking_without_a_code_does_not_change_it() {
    let port = port();
    let a = node(Role::Main, port);
    let b = node(Role::Controlled, port);
    until("главный ПК слушает", || a.hub.peek().link == LinkState::Waiting);
    let code = a.hub.peek().code.clone().unwrap();
    for _ in 0..7 {
        *b.hub.connect_request.lock().unwrap() = Some(ConnectRequest { address: format!("127.0.0.1:{port}"), code: None });
        until("просьба ввести код", || {
            b.hub.connect_request.lock().unwrap().is_none() && matches!(b.hub.peek().link, LinkState::NeedCode { .. })
        });
    }
    assert_eq!(a.hub.peek().code.as_ref(), Some(&code));
    connect(&b, port, &code);
    ready(&a, &b);
}

#[test]
fn input_reaches_only_the_controlled_pc() {
    let (a, b, _) = paired();
    a.hub.send(Ctl::Enter { x: 1, y: 2 });
    for x in 0..500 {
        a.hub.send(Ctl::Move { x, y: 0 });
    }
    a.hub.send(Ctl::Leave);
    b.hub.send(Ctl::Move { x: 9, y: 9 });
    until("ввод дошёл", || b.seen.lock().unwrap().input.contains(&Ctl::Leave));
    let input = b.seen.lock().unwrap().input.clone();
    assert_eq!(input.first(), Some(&Ctl::Enter { x: 1, y: 2 }));
    assert_eq!(input[input.len() - 2], Ctl::Move { x: 499, y: 0 }, "последняя позиция не теряется");
    thread::sleep(Duration::from_millis(100));
    assert!(a.seen.lock().unwrap().input.is_empty(), "управляемый ПК не может управлять главным");
}

#[test]
fn monitor_mode_opens_and_closes_the_picture_channel() {
    let (a, b, _) = paired();
    let open = |n: &Node| n.seen.lock().unwrap().video_open;
    assert!(a.hub.layout().is_some());

    // Пока режим выключен, канал картинки не открыть.
    a.hub.send(Ctl::Monitor(true));
    thread::sleep(Duration::from_millis(600));
    assert!(!open(&a) && !open(&b));

    a.hub.set_mode(Mode::Monitor);
    until("кадры идут", || b.seen.lock().unwrap().frames.len() > 30);
    assert!(a.hub.layout().is_none(), "курсор не должен уходить на второй ПК как на отдельный");
    // Буфер обмена работает и в этом режиме.
    let items = vec![ClipItem::Text("текст".into())];
    net::send_clipboard(&a.hub, &items);
    until("буфер", || b.seen.lock().unwrap().clipboard == items);

    // Обрыв связи: картинка возвращается после новой просьбы главного.
    a.hub.disconnect();
    until("канал закрыт", || !open(&a) && !open(&b));
    ready(&a, &b);
    a.hub.send(Ctl::Monitor(true));
    until("канал снова открыт", || open(&a) && open(&b));

    // Второй ПК просит выключить режим.
    b.hub.set_mode(Mode::Share);
    until("режим выключен", || a.hub.config().mode == Mode::Share);
    a.hub.send(Ctl::Monitor(false));
    until("канал закрыт", || !open(&a) && !open(&b));
    assert!(a.hub.layout().is_some());
}

#[test]
fn reconnects_without_a_code() {
    let (a, b, _) = paired();
    a.hub.disconnect();
    until("обрыв замечен", || !b.hub.is_connected());
    ready(&a, &b);
}

#[test]
fn unpairing_is_mutual() {
    let (a, b, _) = paired();
    b.hub.unpair(true);
    until("главный забыл", || a.hub.config().peer.is_none() && a.hub.peek().code.is_some());
    assert!(b.hub.config().peer.is_none());
}

#[test]
fn clipboard_goes_both_ways() {
    let (a, b, _) = paired();
    let items = vec![ClipItem::Text("привет".into()), ClipItem::Dib(vec![7; 5_000_000])];
    net::send_clipboard(&a.hub, &items);
    until("буфер", || b.seen.lock().unwrap().clipboard == items);
    net::send_clipboard(&b.hub, &items[..1]);
    until("буфер обратно", || a.seen.lock().unwrap().clipboard == items[..1]);
}

fn noise(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

fn sample(root: &Path) -> PathBuf {
    let dir = root.join("Проект v1.2");
    fs::create_dir_all(dir.join("пусто")).unwrap();
    fs::create_dir_all(dir.join("a/b/c")).unwrap();
    fs::write(dir.join("a/b/c/глубоко.txt"), "ok").unwrap();
    fs::write(dir.join("нулевой"), "").unwrap();
    fs::write(dir.join("ровно.bin"), noise(proto::CHUNK as usize * 2, 3)).unwrap();
    for i in 0..300 {
        fs::write(dir.join(format!("a/{i}.dat")), noise(i * 37, i as u32)).unwrap();
    }
    fs::write(dir.join("большой.bin"), noise(40_000_001, 9)).unwrap();
    dir
}

fn same_tree(a: &Path, b: &Path) {
    let list = |p: &Path| {
        let mut v: Vec<_> = fs::read_dir(p).unwrap().map(|e| e.unwrap().file_name()).collect();
        v.sort();
        v
    };
    assert_eq!(list(a), list(b), "{}", b.display());
    for name in list(a) {
        let (x, y) = (a.join(&name), b.join(&name));
        if x.is_dir() {
            same_tree(&x, &y);
        } else {
            assert!(fs::read(&x).unwrap() == fs::read(&y).unwrap(), "{}", y.display());
            let t = |p: &Path| fs::metadata(p).unwrap().modified().unwrap();
            assert_eq!(t(&x), t(&y));
        }
    }
}

fn state(n: &Node, incoming: bool) -> Option<TransferState> {
    n.hub.peek().transfers.iter().find(|t| t.incoming == incoming).map(|t| t.state.clone())
}

#[test]
fn folder_arrives_intact_and_nothing_is_overwritten() {
    let (a, b, _) = paired();
    let dir = sample(a.dir.path());
    for name in ["Проект v1.2", "Проект v1.2 (2)"] {
        b.hub.ui(|u| u.transfers.clear());
        a.hub.ui(|u| u.transfers.clear());
        transfer::push(&a.hub, vec![dir.clone()]);
        until("приём", || state(&b, true) == Some(TransferState::Done) && state(&a, false) == Some(TransferState::Done));
        same_tree(&dir, &b.dir.path().join("in").join(name));
    }
}

#[test]
fn transfer_survives_a_broken_connection() {
    let (a, b, _) = paired();
    let file = a.dir.path().join("большой.bin");
    fs::write(&file, noise(150_000_000, 5)).unwrap();
    transfer::push(&b.hub, vec![]); // пустая отправка ничего не делает
    transfer::push(&a.hub, vec![file.clone()]);
    until("передача пошла", || b.hub.peek().transfers.first().is_some_and(|t| t.done > 1_000_000));
    a.hub.disconnect();
    until("приём", || state(&b, true) == Some(TransferState::Done));
    assert!(fs::read(&file).unwrap() == fs::read(b.dir.path().join("in/большой.bin")).unwrap());
}

#[test]
fn cancelled_transfer_leaves_no_garbage() {
    let (a, b, _) = paired();
    let file = a.dir.path().join("большой.bin");
    fs::write(&file, noise(150_000_000, 5)).unwrap();
    transfer::push(&a.hub, vec![file]);
    until("передача пошла", || b.hub.peek().transfers.first().is_some_and(|t| t.done > 1_000_000));
    let id = b.hub.peek().transfers[0].id;
    transfer::cancel(&b.hub, id, true);
    until("отмена", || state(&b, true) == Some(TransferState::Cancelled));
    until("отправитель узнал", || matches!(state(&a, false), Some(TransferState::Failed(_))));
    assert_eq!(fs::read_dir(b.dir.path().join("in")).unwrap().count(), 0);
}

#[test]
fn pasted_file_is_read_on_demand() {
    let (a, b, _) = paired();
    let dir = sample(a.dir.path());
    transfer::offer_clipboard(&a.hub, vec![dir.clone()]);
    until("предложение", || !b.seen.lock().unwrap().offers.is_empty());
    let offer = b.seen.lock().unwrap().offers[0];
    let entries = transfer::fetch_manifest(&b.hub, offer, None).unwrap();
    let index = entries.iter().position(|e| e.path.ends_with("большой.bin")).unwrap();
    let expected = fs::read(dir.join("большой.bin")).unwrap();
    let mut reader = RangeReader::new(b.hub.clone(), offer, index as u32, entries[index].size);

    let mut got = Vec::new();
    let mut chunk = vec![0; 100_003];
    loop {
        let n = reader.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&chunk[..n]);
    }
    assert!(got == expected);
    // Прыжки по файлу.
    for pos in [30_000_000usize, 5, 40_000_000, 262_144] {
        reader.seek(pos as u64);
        let n = reader.read(&mut chunk[..1000]).unwrap();
        assert_eq!(&chunk[..n], &expected[pos..pos + n]);
        assert!(n == 1000 || pos + n == expected.len());
    }
}

/// Замер, а не проверка: `cargo test --release -- --ignored --nocapture`.
#[test]
#[ignore]
fn throughput() {
    let (a, b, _) = paired();
    let file = a.dir.path().join("гигабайт.bin");
    fs::write(&file, noise(1 << 30, 5)).unwrap();
    let start = Instant::now();
    transfer::push(&a.hub, vec![file]);
    until("приём", || state(&b, true) == Some(TransferState::Done));
    println!("файл: {:.0} МБ/с", 1024.0 / start.elapsed().as_secs_f64());

    // Задержка ввода, пока по соседнему соединению идёт файл.
    transfer::push(&a.hub, vec![a.dir.path().join("гигабайт.bin")]);
    let mut worst = Duration::ZERO;
    let mut sum = Duration::ZERO;
    for x in 0..200 {
        let start = Instant::now();
        a.hub.send(Ctl::Move { x, y: 7 });
        while b.seen.lock().unwrap().input.last() != Some(&Ctl::Move { x, y: 7 }) {
            std::hint::spin_loop();
        }
        worst = worst.max(start.elapsed());
        sum += start.elapsed();
        thread::sleep(Duration::from_millis(2));
    }
    println!("ввод во время передачи: в среднем {:?}, худшее {worst:?}", sum / 200);
}
