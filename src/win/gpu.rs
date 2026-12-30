//! Видеокарта: устройство Direct3D 11 и пересчёт цвета RGB ↔ NV12.

use std::mem::ManuallyDrop;

use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
use windows::core::{Interface, Result};

#[derive(Clone)]
pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

/// Вызов, который возвращает объект через указатель.
pub fn made<T>(f: impl FnOnce(&mut Option<T>) -> Result<()>) -> Result<T> {
    let mut out = None;
    f(&mut out)?;
    out.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))
}

impl Gpu {
    /// `None` — видеокарта по умолчанию.
    pub fn new(adapter: Option<&IDXGIAdapter>) -> Result<Self> {
        let kind = if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE };
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(adapter, kind, HMODULE::default(), flags, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context))?;
        }
        let (device, context) = (device.expect("устройство создано"), context.expect("контекст создан"));
        // Кодек работает с тем же устройством из своих потоков.
        let _ = unsafe { context.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true) };
        Ok(Self { device, context })
    }

    pub fn texture(&self, size: (u32, u32), format: DXGI_FORMAT, bind: D3D11_BIND_FLAG) -> Result<ID3D11Texture2D> {
        self.texture_with(size, format, bind, D3D11_USAGE_DEFAULT, 0)
    }

    pub fn texture_with(&self, size: (u32, u32), format: DXGI_FORMAT, bind: D3D11_BIND_FLAG, usage: D3D11_USAGE, cpu: u32) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: usage,
            BindFlags: bind.0 as u32,
            CPUAccessFlags: cpu,
            MiscFlags: 0,
        };
        made(|t| unsafe { self.device.CreateTexture2D(&desc, None, Some(t)) })
    }
}

/// Пересчёт цвета на видеокарте.
pub struct Converter {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

// Битовые поля D3D11_VIDEO_PROCESSOR_COLOR_SPACE.
const RGB_FULL: u32 = 2 << 4;
const BT709_LIMITED: u32 = 1 << 2 | 1 << 4;

impl Converter {
    pub fn new(gpu: &Gpu, size: (u32, u32), to_rgb: bool) -> Result<Self> {
        let device: ID3D11VideoDevice = gpu.device.cast()?;
        let context: ID3D11VideoContext = gpu.context.cast()?;
        let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: size.0,
            InputHeight: size.1,
            OutputFrameRate: rate,
            OutputWidth: size.0,
            OutputHeight: size.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        unsafe {
            let enumerator = device.CreateVideoProcessorEnumerator(&desc)?;
            let processor = device.CreateVideoProcessor(&enumerator, 0)?;
            let space = |bits| D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: bits };
            let (from, to) = if to_rgb { (BT709_LIMITED, RGB_FULL) } else { (RGB_FULL, BT709_LIMITED) };
            context.VideoProcessorSetStreamColorSpace(&processor, 0, &space(from));
            context.VideoProcessorSetOutputColorSpace(&processor, &space(to));
            context.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            // «Улучшения» драйвера исказили бы текст.
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            // Декодер выравнивает кадр до 16 строк: берём только видимую часть.
            let rect = RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 };
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&rect));
            context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&rect));
            Ok(Self { device, context, enumerator, processor })
        }
    }

    pub fn run(&self, from: &ID3D11Texture2D, slice: u32, to: &ID3D11Texture2D) -> Result<()> {
        let input = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: slice } },
        };
        let output = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC { ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D, ..Default::default() };
        unsafe {
            let input = made(|v| self.device.CreateVideoProcessorInputView(from, &self.enumerator, &input, Some(v)))?;
            let output = made(|v| self.device.CreateVideoProcessorOutputView(to, &self.enumerator, &output, Some(v)))?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM { Enable: true.into(), pInputSurface: ManuallyDrop::new(Some(input)), ..Default::default() };
            let result = self.context.VideoProcessorBlt(&self.processor, &output, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result
        }
    }
}
