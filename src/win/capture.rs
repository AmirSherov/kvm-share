//! Главный ПК: захват виртуального монитора и отправка картинки.
//!
//! Кадр захватывается, только когда на экране что-то изменилось. Пока второй ПК
//! не подтвердил показ прошлых кадров, новые не сжимаются: на медленной сети
//! падает частота, но задержка не копится.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, Result};

use super::codec::{Encoder, init_thread};
use super::display;
use super::gpu::{Converter, Gpu};
use crate::hub::{Hub, VideoStats};
use crate::proto::{Video, VideoReply};
use crate::transport::{Secure, SecureWriter};

const FPS: u32 = 60;
/// Сколько кадров может быть в пути одновременно.
const IN_FLIGHT: usize = 3;
/// Столько раз досылаем замерший экран, чтобы текст стал чётким.
const REFINE: u32 = 12;
const KEEP_ALIVE: Duration = Duration::from_secs(1);
const MIN_BITRATE: u32 = 2_500_000;

/// Отправленные, но ещё не показанные кадры.
#[derive(Default)]
struct Flight {
    sent: VecDeque<(u32, Instant)>,
    delay: f32,
}

impl Flight {
    fn shown(&mut self, id: u32) {
        // Показ кадра означает, что и все прежние уже не в пути.
        while let Some((first, at)) = self.sent.front().copied() {
            if first > id {
                break;
            }
            self.sent.pop_front();
            if first == id {
                let ms = at.elapsed().as_secs_f32() * 1000.0;
                self.delay = if self.delay == 0.0 { ms } else { self.delay * 0.9 + ms * 0.1 };
            }
        }
    }
}

struct Shared {
    alive: AtomicBool,
    need_key: AtomicBool,
    flight: Mutex<Flight>,
}

pub fn run(hub: &Arc<Hub>, secure: Secure) {
    init_thread();
    let shared = Arc::new(Shared { alive: AtomicBool::new(true), need_key: AtomicBool::new(false), flight: Mutex::default() });
    let Secure { mut reader, writer, .. } = secure;
    let s = shared.clone();
    let replies = thread::spawn(move || {
        while let Ok(reply) = reader.recv::<VideoReply>() {
            match reply {
                VideoReply::Shown(id) => s.flight.lock().unwrap().shown(id),
                VideoReply::NeedKey => s.need_key.store(true, Ordering::SeqCst),
                VideoReply::KeepAlive => {}
            }
        }
        s.alive.store(false, Ordering::SeqCst);
    });
    log::info!("передаю картинку второго монитора");
    let mut out = Sender { hub: hub.clone(), shared, writer, next_id: 0, last: Instant::now() };
    if let Err(e) = out.run() {
        log::info!("передача картинки закончена: {e}");
    }
    hub.ui(|ui| ui.monitor.stats = None);
    hub.drop_video(); // разбудит поток ответов
    let _ = replies.join();
}

struct Sender {
    hub: Arc<Hub>,
    shared: Arc<Shared>,
    writer: SecureWriter,
    next_id: u32,
    last: Instant,
}

/// Почему закончился захват: сеть или сам экран.
enum Stop {
    Network(io::Error),
    Screen(windows::core::Error),
}
impl From<io::Error> for Stop {
    fn from(e: io::Error) -> Self {
        Stop::Network(e)
    }
}
impl From<windows::core::Error> for Stop {
    fn from(e: windows::core::Error) -> Self {
        Stop::Screen(e)
    }
}

impl Sender {
    fn send(&mut self, message: &Video) -> io::Result<()> {
        self.last = Instant::now();
        self.writer.send(message)
    }

    fn check(&mut self) -> io::Result<()> {
        if !self.shared.alive.load(Ordering::SeqCst) {
            return Err(io::Error::other("второй ПК закрыл канал"));
        }
        if self.last.elapsed() > KEEP_ALIVE {
            self.send(&Video::KeepAlive)?;
        }
        Ok(())
    }

    fn run(&mut self) -> io::Result<()> {
        let mut quiet = false;
        loop {
            self.check()?;
            if let Some(name) = display::active() {
                match self.screen(&name) {
                    Ok(()) => quiet = false,
                    Err(Stop::Network(e)) => return Err(e),
                    // Обычное дело: сменилось разрешение, открылся UAC, уснула видеокарта.
                    Err(Stop::Screen(e)) => {
                        if !std::mem::replace(&mut quiet, true) {
                            log::info!("захват прерван, начинаю заново: {e}");
                        }
                    }
                }
            }
            thread::sleep(Duration::from_millis(150));
        }
    }

    /// Передавать экран, пока он не изменится.
    fn screen(&mut self, name: &str) -> std::result::Result<(), Stop> {
        let (gpu, luid, output) = open(name)?;
        let duplication = unsafe { output.DuplicateOutput1(&gpu.device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM])? };
        let mode = unsafe { duplication.GetDesc() }.ModeDesc;
        let size = (mode.Width & !1, mode.Height & !1);
        let quality = self.hub.config().monitor_quality;
        let top = quality.bitrate(size.0, size.1, FPS);
        let mut bitrate = top;
        let mut encoder = Encoder::new(&gpu, Some(luid), size, FPS, bitrate)?;
        let converter = Converter::new(&gpu, size, false)?;
        let desktop = gpu.texture((mode.Width, mode.Height), DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE)?;
        // Кодек читает кадры не сразу, поэтому пишем их по кругу.
        let ring = (0..6).map(|_| gpu.texture(size, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET)).collect::<Result<Vec<_>>>()?;
        log::info!("второй монитор {}×{}, {} Мбит/с, кодек: {}", size.0, size.1, bitrate / 1_000_000, if encoder.hardware { "видеокарта" } else { "процессор" });

        self.shared.flight.lock().unwrap().sent.clear();
        self.shared.need_key.store(true, Ordering::SeqCst);
        self.send(&Video::Start { width: size.0, height: size.1, fps: FPS })?;

        let interval = Duration::from_secs(1) / FPS;
        let mut next = Instant::now();
        let (mut have_frame, mut changed, mut refine) = (false, false, 0);
        let mut turn = 0;
        let mut stats = Stats::new();
        loop {
            self.check()?;
            if self.hub.config().monitor_quality != quality {
                return Ok(()); // начнём заново с новыми настройками
            }
            let key = self.shared.need_key.load(Ordering::SeqCst);
            let pending = have_frame && (changed || refine > 0 || key);
            let free = self.shared.flight.lock().unwrap().sent.len() < IN_FLIGHT;
            let wait = match (pending, free) {
                (true, true) => next.saturating_duration_since(Instant::now()).as_millis() as u32,
                (true, false) => 2,
                (false, _) => 100,
            };

            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match unsafe { duplication.AcquireNextFrame(wait, &mut info, &mut resource) } {
                Ok(()) => {
                    let cursor = self.cursor(&duplication, &info);
                    if info.LastPresentTime != 0 || !have_frame {
                        let copied = resource.as_ref().map(|r| r.cast::<ID3D11Texture2D>());
                        if let Some(Ok(texture)) = copied {
                            unsafe { gpu.context.CopyResource(&desktop, &texture) };
                            (have_frame, changed) = (true, true);
                        }
                    }
                    unsafe { duplication.ReleaseFrame()? };
                    cursor?;
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                Err(e) => return Err(e.into()),
            }

            let pending = have_frame && (changed || refine > 0 || key);
            if pending && !free {
                stats.waited = true;
            }
            if pending && free && Instant::now() >= next {
                let started = Instant::now();
                next = (next + interval).max(started);
                refine = if changed { REFINE } else { refine.saturating_sub(1) };
                changed = false;
                turn = (turn + 1) % ring.len();
                converter.run(&desktop, 0, &ring[turn])?;
                let key = self.shared.need_key.swap(false, Ordering::SeqCst);
                for packet in encoder.encode(&ring[turn], key)? {
                    self.next_id = self.next_id.wrapping_add(1);
                    self.shared.flight.lock().unwrap().sent.push_back((self.next_id, started));
                    stats.bytes += packet.data.len();
                    stats.frames += 1;
                    self.send(&Video::Frame { id: self.next_id, data: packet.data })?;
                }
            }
            if let Some(slow) = stats.tick(&self.hub, &self.shared) {
                // Сеть не успевает — меньше трафика; успевает — осторожно назад.
                let wanted = if slow { bitrate / 4 * 3 } else { bitrate + bitrate / 10 }.clamp(MIN_BITRATE.min(top), top);
                if wanted != bitrate {
                    bitrate = wanted;
                    encoder.set_bitrate(bitrate);
                    log::debug!("поток картинки: {} Мбит/с", bitrate / 1_000_000);
                }
            }
        }
    }

    fn cursor(&mut self, duplication: &IDXGIOutputDuplication, info: &DXGI_OUTDUPL_FRAME_INFO) -> std::result::Result<(), Stop> {
        if info.PointerShapeBufferSize > 0 {
            let mut data = vec![0u8; info.PointerShapeBufferSize as usize];
            let (mut needed, mut shape) = (0, DXGI_OUTDUPL_POINTER_SHAPE_INFO::default());
            unsafe { duplication.GetFramePointerShape(data.len() as u32, data.as_mut_ptr() as *mut _, &mut needed, &mut shape)? };
            if let Some((width, height, rgba)) = cursor_image(&shape, &data) {
                self.send(&Video::CursorShape { width, height, rgba })?;
            }
        }
        if info.LastMouseUpdateTime != 0 {
            let p = info.PointerPosition;
            self.send(&Video::Cursor(p.Visible.as_bool().then_some((p.Position.x, p.Position.y))))?;
        }
        Ok(())
    }
}

struct Stats {
    since: Instant,
    frames: u32,
    bytes: usize,
    waited: bool,
    slow_seconds: u32,
}

impl Stats {
    fn new() -> Self {
        Self { since: Instant::now(), frames: 0, bytes: 0, waited: false, slow_seconds: 0 }
    }
    /// Раз в секунду: показать цифры и сказать, успевает ли сеть.
    fn tick(&mut self, hub: &Hub, shared: &Shared) -> Option<bool> {
        let elapsed = self.since.elapsed();
        if elapsed < Duration::from_secs(1) {
            return None;
        }
        let delay_ms = shared.flight.lock().unwrap().delay;
        let view = VideoStats {
            fps: (self.frames as f32 / elapsed.as_secs_f32()).round() as u32,
            delay_ms,
            mbit: self.bytes as f32 * 8.0 / elapsed.as_secs_f32() / 1e6,
        };
        hub.ui(|ui| ui.monitor.stats = Some(view));
        // Одиночная заминка — не повод портить картинку.
        self.slow_seconds = if self.waited && delay_ms > 40.0 { self.slow_seconds + 1 } else { 0 };
        let slow = self.slow_seconds >= 2;
        *self = Self { slow_seconds: if slow { 0 } else { self.slow_seconds }, ..Self::new() };
        Some(slow)
    }
}

/// Видеокарта и выход, к которым подключён монитор `name`.
fn open(name: &str) -> Result<(Gpu, LUID, IDXGIOutput5)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut a = 0;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            a += 1;
            let mut o = 0;
            while let Ok(output) = adapter.EnumOutputs(o) {
                o += 1;
                let device = output.GetDesc()?.DeviceName;
                let len = device.iter().position(|c| *c == 0).unwrap_or(device.len());
                if String::from_utf16_lossy(&device[..len]) == name {
                    let gpu = Gpu::new(Some(&adapter.cast()?))?;
                    return Ok((gpu, adapter.GetDesc1()?.AdapterLuid, output.cast()?));
                }
            }
        }
    }
    Err(DXGI_ERROR_NOT_FOUND.into())
}

/// Метка пикселя, под которым фон инвертируется (текстовый курсор).
const INVERT: [u8; 4] = [255, 255, 255, 1];

fn cursor_image(info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let (w, pitch) = (info.Width as usize, info.Pitch as usize);
    let kind = DXGI_OUTDUPL_POINTER_SHAPE_TYPE(info.Type as i32);
    let mono = kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME;
    // У чёрно-белого курсора две маски одна под другой.
    let h = if mono { info.Height as usize / 2 } else { info.Height as usize };
    if w == 0 || h == 0 || w > 512 || h > 512 || data.len() < pitch * info.Height as usize {
        return None;
    }
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            out.extend(if mono {
                let bit = |row: usize| data[row * pitch + x / 8] >> (7 - x % 8) & 1;
                match (bit(y), bit(y + h)) {
                    (0, 0) => [0, 0, 0, 255],
                    (0, _) => [255, 255, 255, 255],
                    (_, 0) => [0; 4],
                    _ => INVERT,
                }
            } else {
                let i = y * pitch + x * 4;
                let [b, g, r, a] = [data[i], data[i + 1], data[i + 2], data[i + 3]];
                if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR {
                    // Единица занята меткой инверсии, а глазу она не видна.
                    if a <= 1 { [0; 4] } else { [r, g, b, a] }
                } else if a == 0 {
                    [r, g, b, 255]
                } else if (r, g, b) == (0, 0, 0) {
                    [0; 4]
                } else {
                    INVERT
                }
            });
        }
    }
    Some((w as u32, h as u32, out))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acknowledging_a_frame_frees_all_earlier_ones() {
        let mut f = Flight::default();
        for id in 1..=3 {
            f.sent.push_back((id, Instant::now()));
        }
        f.shown(2);
        assert_eq!(f.sent.len(), 1);
        f.shown(2);
        assert_eq!(f.sent.len(), 1);
        f.shown(3);
        assert!(f.sent.is_empty());
    }

    #[test]
    fn cursor_masks_become_pixels() {
        let shape = |kind: DXGI_OUTDUPL_POINTER_SHAPE_TYPE, height, pitch| DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: kind.0 as u32,
            Width: if pitch == 1 { 4 } else { 2 },
            Height: height,
            Pitch: pitch,
            ..Default::default()
        };
        let mono = shape(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, 2, 1);
        let (w, h, px) = cursor_image(&mono, &[0b0011_0000, 0b0101_0000]).unwrap();
        assert_eq!((w, h), (4, 1));
        assert_eq!(px, [[0, 0, 0, 255], [255; 4], [0; 4], INVERT].concat());

        let masked = shape(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, 1, 8);
        assert_eq!(cursor_image(&masked, &[1, 2, 3, 0, 0, 0, 0, 255]).unwrap().2, [[3, 2, 1, 255], [0; 4]].concat());
        assert!(cursor_image(&masked, &[0; 3]).is_none(), "обрезанные данные не читаем");
    }
}
