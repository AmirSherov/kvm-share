//! Второй ПК: окно на весь экран с картинкой монитора главного ПК.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCSTR, Result, s, w};

use super::codec::{Decoder, init_thread};
use super::gpu::{Converter, Gpu, made};
use crate::config::Mode;
use crate::hub::Hub;
use crate::proto::{Video, VideoReply};
use crate::transport::{Secure, SecureWriter};

const MAX_SIDE: u32 = 8192;
const KEEP_ALIVE: Duration = Duration::from_secs(1);
/// Сколько свой курсор виден после движения мыши этого ПК.
const CURSOR_SHOWN: Duration = Duration::from_secs(2);

thread_local! {
    static HUB: RefCell<Option<Arc<Hub>>> = const { RefCell::new(None) };
    static RESIZED: Cell<bool> = const { Cell::new(false) };
    static MOUSE: Cell<(isize, Option<Instant>)> = const { Cell::new((0, None)) };
}

/// Очередь от сетевого потока к окну.
struct Inbox {
    queue: Mutex<VecDeque<Video>>,
    alive: AtomicBool,
    event: isize,
}

impl Inbox {
    fn wake(&self) {
        let _ = unsafe { SetEvent(HANDLE(self.event as *mut _)) };
    }
}

/// `windowed` — обычное небольшое окно, чтобы отладить обе копии на одном ПК.
pub fn run(hub: &Arc<Hub>, secure: Secure, windowed: bool) {
    init_thread();
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else { return };
    let inbox = Arc::new(Inbox { queue: Mutex::default(), alive: AtomicBool::new(true), event: event.0 as isize });
    let Secure { mut reader, mut writer, .. } = secure;
    let i = inbox.clone();
    let network = thread::spawn(move || {
        while let Ok(message) = reader.recv::<Video>() {
            i.queue.lock().unwrap().push_back(message);
            i.wake();
        }
        i.alive.store(false, Ordering::SeqCst);
        i.wake();
    });
    HUB.set(Some(hub.clone()));
    match Window::open(windowed) {
        Ok(mut window) => {
            log::info!("этот ПК работает монитором");
            if let Err(e) = window.run(&inbox, event, &mut writer) {
                log::error!("показ картинки прерван: {e}");
                hub.ui(|ui| ui.error = Some(format!("Не удалось показать картинку главного ПК: {}", e.message())));
            }
        }
        Err(e) => {
            log::error!("окно монитора: {e}");
            hub.ui(|ui| ui.error = Some(format!("Не удалось открыть экран второго монитора: {}", e.message())));
            thread::sleep(Duration::from_secs(2)); // не долбим главный ПК повторами
        }
    }
    HUB.set(None);
    hub.drop_video();
    let _ = network.join();
    let _ = unsafe { CloseHandle(event) };
    log::info!("режим монитора закончен");
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match message {
        WM_KEYDOWN if w.0 as u16 == VK_ESCAPE.0 => leave(),
        WM_LBUTTONDBLCLK | WM_CLOSE => leave(),
        WM_DISPLAYCHANGE | WM_SIZE | WM_DPICHANGED => RESIZED.set(true),
        WM_MOUSEMOVE => {
            // Windows шлёт это сообщение и без настоящего движения.
            let (last, _) = MOUSE.get();
            if last != l.0 {
                MOUSE.set((l.0, (last != 0).then(Instant::now)));
            }
            return LRESULT(0);
        }
        WM_SETCURSOR if l.0 as u32 & 0xFFFF == HTCLIENT => {
            let visible = MOUSE.get().1.is_some_and(|t| t.elapsed() < CURSOR_SHOWN);
            unsafe { SetCursor(if visible { LoadCursorW(None, IDC_ARROW).ok() } else { None }) };
            return LRESULT(1);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let _ = unsafe { ValidateRect(Some(window), None) };
            RESIZED.set(true);
            return LRESULT(0);
        }
        _ => return unsafe { DefWindowProcW(window, message, w, l) },
    }
    LRESULT(0)
}

/// Esc или двойной щелчок: попросить главный ПК выключить режим.
fn leave() {
    HUB.with_borrow(|h| {
        if let Some(hub) = h {
            hub.set_mode(Mode::Share);
        }
    });
}

/// Поток картинки одного размера.
struct Stream {
    decoder: Decoder,
    converter: Converter,
    canvas: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    size: (u32, u32),
    has_picture: bool,
}

struct Window {
    hwnd: HWND,
    windowed: bool,
    gpu: Gpu,
    swap: IDXGISwapChain1,
    target: Option<ID3D11RenderTargetView>,
    size: (u32, u32),
    draw: Painter,
    stream: Option<Stream>,
    cursor: Option<(i32, i32)>,
    shape: Option<(ID3D11ShaderResourceView, (u32, u32))>,
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

fn screen_size() -> (i32, i32) {
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

fn create(windowed: bool) -> Result<HWND> {
    unsafe {
        let class = w!("KvmShareMonitor");
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(window_proc),
            hInstance: super::module(),
            lpszClassName: class,
            hIcon: LoadIconW(Some(super::module()), windows::core::PCWSTR(1 as _)).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc); // повторная регистрация безвредна
        let (style, ex, (w, h)) =
            if windowed { (WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), (960, 600)) } else { (WS_POPUP, WS_EX_TOPMOST, screen_size()) };
        let hwnd = CreateWindowExW(ex, class, w!("KVM Share — второй монитор"), style, 0, 0, w, h, None, None, Some(super::module()), None)?;
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        if !windowed {
            let _ = SetForegroundWindow(hwnd); // чтобы работал Esc
        }
        Ok(hwnd)
    }
}

impl Window {
    fn open(windowed: bool) -> Result<Self> {
        let gpu = Gpu::new(None)?;
        let draw = Painter::new(&gpu)?;
        MOUSE.set((0, None));
        let hwnd = create(windowed)?;
        let swap = Self::swap_chain(&gpu, hwnd).inspect_err(|_| {
            let _ = unsafe { DestroyWindow(hwnd) };
        })?;
        unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
        Ok(Self { hwnd, windowed, gpu, swap, target: None, size: (0, 0), draw, stream: None, cursor: None, shape: None })
    }

    fn swap_chain(gpu: &Gpu, hwnd: HWND) -> Result<IDXGISwapChain1> {
        unsafe {
            let device: IDXGIDevice1 = gpu.device.cast()?;
            device.SetMaximumFrameLatency(1)?;
            let factory: IDXGIFactory2 = device.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let swap = factory.CreateSwapChainForHwnd(&gpu.device, hwnd, &desc, None, None)?;
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            Ok(swap)
        }
    }

    fn run(&mut self, inbox: &Inbox, event: HANDLE, writer: &mut SecureWriter) -> Result<()> {
        let mut last_reply = Instant::now();
        let mut broken = 0;
        while inbox.alive.load(Ordering::SeqCst) {
            unsafe {
                // Окно спит, пока нет ни сообщений, ни кадров.
                MsgWaitForMultipleObjectsEx(Some(&[event]), 200, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                let mut message = MSG::default();
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            let mut dirty = RESIZED.take();
            let mut shown = None;
            let mut need_key = false;
            for message in std::mem::take(&mut *inbox.queue.lock().unwrap()) {
                match message {
                    Video::Start { width, height, fps } => {
                        if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
                            return Err(E_INVALIDARG.into());
                        }
                        self.stream = None;
                        self.stream = Some(self.start((width, height), fps.clamp(1, 240))?);
                    }
                    Video::Frame { id, data } => {
                        shown = Some(id);
                        match self.frame(&data) {
                            Ok(new) => (dirty, broken) = (dirty | new, 0),
                            Err(e) => {
                                broken += 1;
                                log::warn!("кадр не раскодирован: {e}");
                                if broken > 60 {
                                    return Err(e);
                                }
                                need_key = true;
                            }
                        }
                    }
                    Video::Cursor(place) => {
                        dirty |= self.cursor != place;
                        self.cursor = place;
                    }
                    Video::CursorShape { width, height, rgba } => {
                        self.shape = self.cursor_texture(width, height, &rgba)?;
                        dirty = true;
                    }
                    Video::KeepAlive => {}
                }
            }
            if dirty {
                self.paint()?;
            }
            let mut replies = Vec::new();
            replies.extend(shown.map(VideoReply::Shown));
            replies.extend(need_key.then_some(VideoReply::NeedKey));
            if replies.is_empty() && last_reply.elapsed() > KEEP_ALIVE {
                replies.push(VideoReply::KeepAlive);
            }
            for reply in replies {
                last_reply = Instant::now();
                if writer.send(&reply).is_err() {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn start(&self, size: (u32, u32), fps: u32) -> Result<Stream> {
        let canvas = self.gpu.texture(size, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE)?;
        let view = made(|v| unsafe { self.gpu.device.CreateShaderResourceView(&canvas, None, Some(v)) })?;
        Ok(Stream { decoder: Decoder::new(&self.gpu, size, fps)?, converter: Converter::new(&self.gpu, size, true)?, canvas, view, size, has_picture: false })
    }

    fn frame(&mut self, data: &[u8]) -> Result<bool> {
        let Some(s) = &mut self.stream else { return Ok(false) };
        let Some(picture) = s.decoder.decode(data)? else { return Ok(false) };
        s.converter.run(&picture.texture, picture.slice, &s.canvas)?;
        s.has_picture = true;
        Ok(true)
    }

    fn cursor_texture(&self, width: u32, height: u32, rgba: &[u8]) -> Result<Option<(ID3D11ShaderResourceView, (u32, u32))>> {
        if width == 0 || height == 0 || width > 512 || height > 512 || rgba.len() != (width * height * 4) as usize {
            return Ok(None);
        }
        let texture = self.gpu.texture((width, height), DXGI_FORMAT_R8G8B8A8_UNORM, D3D11_BIND_SHADER_RESOURCE)?;
        unsafe { self.gpu.context.UpdateSubresource(&texture, 0, None, rgba.as_ptr() as *const _, width * 4, 0) };
        let view = made(|v| unsafe { self.gpu.device.CreateShaderResourceView(&texture, None, Some(v)) })?;
        Ok(Some((view, (width, height))))
    }

    /// Подогнать окно под экран, а буферы под окно.
    fn fit(&mut self) -> Result<()> {
        unsafe {
            if !self.windowed {
                let (w, h) = screen_size();
                let mut r = RECT::default();
                let _ = GetWindowRect(self.hwnd, &mut r);
                if (r.left, r.top, r.right, r.bottom) != (0, 0, w, h) {
                    let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, w, h, SWP_NOACTIVATE);
                }
            }
            let mut r = RECT::default();
            GetClientRect(self.hwnd, &mut r)?;
            let size = (r.right.max(1) as u32, r.bottom.max(1) as u32);
            if self.target.is_none() || self.size != size {
                self.gpu.context.OMSetRenderTargets(None, None);
                self.target = None;
                self.swap.ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
                let back: ID3D11Texture2D = self.swap.GetBuffer(0)?;
                self.target = Some(made(|t| self.gpu.device.CreateRenderTargetView(&back, None, Some(t)))?);
                self.size = size;
            }
        }
        Ok(())
    }

    fn paint(&mut self) -> Result<()> {
        self.fit()?;
        let Some(target) = &self.target else { return Ok(()) };
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        unsafe {
            let c = &self.gpu.context;
            c.ClearRenderTargetView(target, &[0.0, 0.0, 0.0, 1.0]);
            c.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            c.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w, Height: h, MinDepth: 0.0, MaxDepth: 1.0 }]));
            if let Some(s) = self.stream.as_ref().filter(|s| s.has_picture) {
                let place = letterbox(self.size, s.size);
                self.draw.quad(c, &s.view, place, (w, h), Blend::None);
                if let (Some((x, y)), Some((shape, size))) = (self.cursor, &self.shape) {
                    let k = place.2 / s.size.0 as f32;
                    let at = (place.0 + x as f32 * k, place.1 + y as f32 * k, size.0 as f32 * k, size.1 as f32 * k);
                    self.draw.quad(c, shape, at, (w, h), Blend::Alpha);
                    self.draw.quad(c, shape, at, (w, h), Blend::Invert);
                }
            }
            // Без ожидания кадровой развёртки: свежий кадр важнее очереди.
            self.swap.Present(0, DXGI_PRESENT(0)).ok()
        }
    }
}

/// Куда вписать картинку, сохранив пропорции: x, y, ширина, высота.
fn letterbox(window: (u32, u32), picture: (u32, u32)) -> (f32, f32, f32, f32) {
    let (ww, wh, pw, ph) = (window.0 as f32, window.1 as f32, picture.0 as f32, picture.1 as f32);
    let k = (ww / pw).min(wh / ph);
    let (w, h) = ((pw * k).round(), (ph * k).round());
    (((ww - w) / 2.0).floor(), ((wh - h) / 2.0).floor(), w, h)
}

#[derive(Clone, Copy, PartialEq)]
enum Blend {
    None,
    Alpha,
    /// Инвертировать фон под помеченными пикселями.
    Invert,
}

const SHADER: &str = r"
cbuffer Place : register(b0) { float4 rect; };
Texture2D image : register(t0);
SamplerState smooth : register(s0);
struct V { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
V vs(uint id : SV_VertexID) {
    V v;
    v.uv = float2(id & 1, id >> 1);
    v.pos = float4(lerp(rect.x, rect.z, v.uv.x), lerp(rect.y, rect.w, v.uv.y), 0, 1);
    return v;
}
float4 plain(V v) : SV_Target { return float4(image.Sample(smooth, v.uv).rgb, 1); }
bool marked(float a) { return a > 0.002 && a < 0.006; }
float4 cursor(V v) : SV_Target {
    float4 c = image.Sample(smooth, v.uv);
    if (c.a < 0.006) discard;
    return c;
}
float4 invert(V v) : SV_Target {
    if (!marked(image.Sample(smooth, v.uv).a)) discard;
    return float4(1, 1, 1, 1);
}";

/// Рисует картинку и курсор прямоугольниками.
struct Painter {
    vertex: ID3D11VertexShader,
    plain: ID3D11PixelShader,
    cursor: ID3D11PixelShader,
    invert: ID3D11PixelShader,
    place: ID3D11Buffer,
    linear: ID3D11SamplerState,
    point: ID3D11SamplerState,
    alpha: ID3D11BlendState,
    inverse: ID3D11BlendState,
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let code = made(|c| unsafe { D3DCompile(SHADER.as_ptr() as *const _, SHADER.len(), None, None, None, entry, target, 0, 0, c, None) })?;
    Ok(unsafe { std::slice::from_raw_parts(code.GetBufferPointer() as *const u8, code.GetBufferSize()) }.to_vec())
}

impl Painter {
    fn new(gpu: &Gpu) -> Result<Self> {
        let d = &gpu.device;
        let pixel = |name| compile(name, s!("ps_4_0")).and_then(|code| made(|p| unsafe { d.CreatePixelShader(&code, None, Some(p)) }));
        let sampler = |filter| {
            let desc = D3D11_SAMPLER_DESC {
                Filter: filter,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            made(|s| unsafe { d.CreateSamplerState(&desc, Some(s)) })
        };
        let blend = |src, dst| {
            let mut desc = D3D11_BLEND_DESC::default();
            desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: src,
                DestBlend: dst,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_ONE,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            made(|b| unsafe { d.CreateBlendState(&desc, Some(b)) })
        };
        let buffer = D3D11_BUFFER_DESC { ByteWidth: 16, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
        Ok(Self {
            vertex: compile(s!("vs"), s!("vs_4_0")).and_then(|code| made(|v| unsafe { d.CreateVertexShader(&code, None, Some(v)) }))?,
            plain: pixel(s!("plain"))?,
            cursor: pixel(s!("cursor"))?,
            invert: pixel(s!("invert"))?,
            place: made(|b| unsafe { d.CreateBuffer(&buffer, None, Some(b)) })?,
            linear: sampler(D3D11_FILTER_MIN_MAG_MIP_LINEAR)?,
            point: sampler(D3D11_FILTER_MIN_MAG_MIP_POINT)?,
            alpha: blend(D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_INV_SRC_ALPHA)?,
            inverse: blend(D3D11_BLEND_INV_DEST_COLOR, D3D11_BLEND_ZERO)?,
        })
    }

    fn quad(&self, c: &ID3D11DeviceContext, view: &ID3D11ShaderResourceView, at: (f32, f32, f32, f32), window: (f32, f32), blend: Blend) {
        let x = |v: f32| v / window.0 * 2.0 - 1.0;
        let y = |v: f32| 1.0 - v / window.1 * 2.0;
        let rect = [x(at.0), y(at.1), x(at.0 + at.2), y(at.1 + at.3)];
        let (shader, state) = match blend {
            Blend::None => (&self.plain, None),
            Blend::Alpha => (&self.cursor, Some(&self.alpha)),
            Blend::Invert => (&self.invert, Some(&self.inverse)),
        };
        // Метку инверсии нельзя сглаживать: она перестанет быть меткой.
        let sampler = if blend == Blend::None { &self.linear } else { &self.point };
        unsafe {
            c.UpdateSubresource(&self.place, 0, None, rect.as_ptr() as *const _, 16, 0);
            c.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            c.VSSetShader(&self.vertex, None);
            c.VSSetConstantBuffers(0, Some(&[Some(self.place.clone())]));
            c.PSSetShader(shader, None);
            c.PSSetShaderResources(0, Some(&[Some(view.clone())]));
            c.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
            c.OMSetBlendState(state, None, u32::MAX);
            c.Draw(4, 0);
            c.PSSetShaderResources(0, Some(&[None])); // текстуру скоро снова перепишут
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_keeps_its_shape() {
        assert_eq!(letterbox((1920, 1080), (1920, 1080)), (0.0, 0.0, 1920.0, 1080.0));
        assert_eq!(letterbox((1920, 1200), (1920, 1080)), (0.0, 60.0, 1920.0, 1080.0));
        assert_eq!(letterbox((3840, 2160), (1080, 1920)), (1312.0, 0.0, 1215.0, 2160.0));
    }

    #[test]
    fn shaders_compile() {
        for (entry, target) in [(s!("vs"), s!("vs_4_0")), (s!("plain"), s!("ps_4_0")), (s!("cursor"), s!("ps_4_0")), (s!("invert"), s!("ps_4_0"))] {
            compile(entry, target).unwrap();
        }
    }
}
