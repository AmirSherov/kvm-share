//! H.264 через Media Foundation: видеокарта, а если она не умеет — процессор.
//! Всё настроено на минимальную задержку: без B-кадров и без очереди.

use std::mem::ManuallyDrop;
use std::sync::Once;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_FAIL, LUID};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{Error, GUID, Interface, Result};

use super::gpu::{Gpu, made};

/// Подготовить поток к работе с кодеками.
pub fn init_thread() {
    static ONCE: Once = Once::new();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        ONCE.call_once(|| {
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
                log::error!("Media Foundation недоступна: {e}");
            }
        });
    }
}

const fn pair(high: u32, low: u32) -> u64 {
    (high as u64) << 32 | low as u64
}

fn video_type(subtype: &GUID, size: (u32, u32), fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pair(size.0, size.1))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(t)
    }
}

fn manager(gpu: &Gpu) -> Result<IMFDXGIDeviceManager> {
    let mut token = 0;
    let m = made(|m| unsafe { MFCreateDXGIDeviceManager(&mut token, m) })?;
    unsafe { m.ResetDevice(&gpu.device, token)? };
    Ok(m)
}

fn set(api: Option<&ICodecAPI>, key: &GUID, value: VARIANT) -> bool {
    api.is_some_and(|a| unsafe { a.SetValue(key, &value) }.is_ok())
}

/// Номера типов NAL в потоке Annex B.
fn nal_types(data: &[u8]) -> impl Iterator<Item = u8> {
    data.windows(4).filter(|w| w[..3] == [0, 0, 1]).map(|w| w[3] & 0x1F)
}

pub struct Packet {
    pub data: Vec<u8>,
    pub key: bool,
}

pub struct Encoder {
    gpu: Gpu,
    transform: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    api: Option<ICodecAPI>,
    /// Сколько кадров аппаратный кодек готов принять.
    ready: u32,
    provides_samples: bool,
    buffer_size: u32,
    staging: Option<ID3D11Texture2D>,
    size: (u32, u32),
    fps: u32,
    frame: i64,
    pub hardware: bool,
}

impl Encoder {
    pub fn new(gpu: &Gpu, luid: Option<LUID>, size: (u32, u32), fps: u32, bitrate: u32) -> Result<Self> {
        for activate in hardware_encoders(luid) {
            let made = unsafe { activate.ActivateObject::<IMFTransform>() }.and_then(|t| Self::setup(gpu, t, true, size, fps, bitrate));
            match made {
                Ok(e) => return Ok(e),
                Err(e) => log::info!("аппаратный кодек не подошёл: {e}"),
            }
        }
        log::info!("видео сжимает процессор");
        let transform: IMFTransform = unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)? };
        Self::setup(gpu, transform, false, size, fps, bitrate)
    }

    fn setup(gpu: &Gpu, transform: IMFTransform, hardware: bool, size: (u32, u32), fps: u32, bitrate: u32) -> Result<Self> {
        unsafe {
            if hardware {
                transform.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager(gpu)?.as_raw() as usize)?;
            }
            let api: Option<ICodecAPI> = transform.cast().ok();
            let a = api.as_ref();
            set(a, &CODECAPI_AVEncCommonRateControlMode, (eAVEncCommonRateControlMode_CBR.0 as u32).into());
            set(a, &CODECAPI_AVEncCommonMeanBitRate, bitrate.into());
            set(a, &CODECAPI_AVLowLatencyMode, true.into());
            set(a, &CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
            // Ключевые кадры только по запросу: они дают заметный всплеск трафика.
            set(a, &CODECAPI_AVEncMPVGOPSize, (fps * 600).into());

            let output = video_type(&MFVideoFormat_H264, size, fps)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            if transform.SetOutputType(0, &output, 0).is_err() {
                output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
                transform.SetOutputType(0, &output, 0)?;
            }
            let input = video_type(&MFVideoFormat_NV12, size, fps)?;
            input.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            input.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            transform.SetInputType(0, &input, 0)?;

            let info = transform.GetOutputStreamInfo(0)?;
            let events = if hardware { Some(transform.cast()?) } else { None };
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let staging = if hardware {
                None
            } else {
                Some(gpu.texture_with(size, DXGI_FORMAT_NV12, D3D11_BIND_FLAG(0), D3D11_USAGE_STAGING, D3D11_CPU_ACCESS_READ.0 as u32)?)
            };
            Ok(Self {
                gpu: gpu.clone(),
                transform,
                events,
                api,
                ready: 0,
                provides_samples: info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 != 0,
                buffer_size: info.cbSize.max(size.0 * size.1 * 2),
                staging,
                size,
                fps,
                frame: 0,
                hardware,
            })
        }
    }

    pub fn set_bitrate(&self, bitrate: u32) {
        set(self.api.as_ref(), &CODECAPI_AVEncCommonMeanBitRate, bitrate.into());
    }

    /// Сжать кадр. Обычно возвращает один пакет, но кодек вправе задержать его
    /// до следующего вызова.
    pub fn encode(&mut self, texture: &ID3D11Texture2D, key: bool) -> Result<Vec<Packet>> {
        if key {
            set(self.api.as_ref(), &CODECAPI_AVEncVideoForceKeyFrame, 1u32.into());
        }
        let sample = self.sample(texture)?;
        let mut packets = Vec::new();
        if self.events.is_none() {
            unsafe { self.transform.ProcessInput(0, &sample, 0)? };
            while let Some(p) = self.output()? {
                packets.push(p);
            }
            return Ok(packets);
        }
        let limit = Instant::now() + Duration::from_millis(500);
        while self.ready == 0 {
            if !self.pump(&mut packets)? {
                if Instant::now() > limit {
                    return Err(Error::new(E_FAIL, "кодек не отвечает"));
                }
                std::thread::sleep(Duration::from_micros(200));
            }
        }
        unsafe { self.transform.ProcessInput(0, &sample, 0)? };
        self.ready -= 1;
        // Некоторые кодеки держат кадр до следующего: не ждём их вечно.
        let before = packets.len();
        let limit = Instant::now() + Duration::from_millis(30);
        while packets.len() == before && Instant::now() < limit {
            if !self.pump(&mut packets)? {
                std::thread::sleep(Duration::from_micros(200));
            }
        }
        Ok(packets)
    }

    /// Обработать одно событие аппаратного кодека; `false` — событий нет.
    fn pump(&mut self, packets: &mut Vec<Packet>) -> Result<bool> {
        let Some(events) = &self.events else { return Ok(false) };
        let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(e) => e,
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(false),
            Err(e) => return Err(e),
        };
        let kind = MF_EVENT_TYPE(unsafe { event.GetType()? } as i32);
        if kind == METransformNeedInput {
            self.ready += 1;
        } else if kind == METransformHaveOutput {
            packets.extend(self.output()?);
        }
        Ok(true)
    }

    fn sample(&mut self, texture: &ID3D11Texture2D) -> Result<IMFSample> {
        unsafe {
            let sample = MFCreateSample()?;
            let buffer = match &self.staging {
                None => {
                    let b = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?;
                    b.SetCurrentLength(b.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
                    b
                }
                Some(staging) => {
                    self.gpu.context.CopyResource(staging, texture);
                    self.read_back(staging)?
                }
            };
            sample.AddBuffer(&buffer)?;
            let duration = 10_000_000 / self.fps as i64;
            sample.SetSampleTime(self.frame * duration)?;
            sample.SetSampleDuration(duration)?;
            self.frame += 1;
            Ok(sample)
        }
    }

    fn read_back(&self, staging: &ID3D11Texture2D) -> Result<IMFMediaBuffer> {
        let (w, h) = (self.size.0 as usize, self.size.1 as usize);
        let rows = h + h / 2;
        unsafe {
            let buffer = MFCreateMemoryBuffer((w * rows) as u32)?;
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.gpu.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let mut to = std::ptr::null_mut();
            let locked = buffer.Lock(&mut to, None, None);
            if locked.is_ok() {
                for y in 0..rows {
                    std::ptr::copy_nonoverlapping((map.pData as *const u8).add(y * map.RowPitch as usize), to.add(y * w), w);
                }
                buffer.Unlock()?;
            }
            self.gpu.context.Unmap(staging, 0);
            locked?;
            buffer.SetCurrentLength((w * rows) as u32)?;
            Ok(buffer)
        }
    }

    fn output(&mut self) -> Result<Option<Packet>> {
        unsafe {
            let sample = if self.provides_samples {
                None
            } else {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(self.buffer_size)?)?;
                Some(s)
            };
            let sample = match process_output(&self.transform, sample) {
                Ok(Some(s)) => s,
                Ok(None) => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.transform.SetOutputType(0, &self.transform.GetOutputAvailableType(0, 0)?, 0)?;
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };
            let mut data = read(&sample)?;
            let key = nal_types(&data).any(|t| t == 5);
            if key && !nal_types(&data).any(|t| t == 7) {
                // Без параметров потока (SPS/PPS) декодер не начнёт.
                let current = self.transform.GetOutputCurrentType(0)?;
                if let Ok(len) = current.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                    let mut header = vec![0; len as usize];
                    current.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)?;
                    header.append(&mut data);
                    data = header;
                }
            }
            Ok((!data.is_empty()).then_some(Packet { data, key }))
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.transform.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
        }
    }
}

fn hardware_encoders(luid: Option<LUID>) -> Vec<IMFActivate> {
    let kind = |sub| MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: sub };
    let (input, output) = (kind(MFVideoFormat_NV12), kind(MFVideoFormat_H264));
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    let mut list = std::ptr::null_mut();
    let mut count = 0;
    unsafe {
        // Кодек должен быть на той же видеокарте, что и захваченный экран.
        let attributes = luid.and_then(|l| {
            let a: IMFAttributes = made(|a| MFCreateAttributes(a, 1)).ok()?;
            let bytes = std::slice::from_raw_parts(&l as *const LUID as *const u8, size_of::<LUID>());
            a.SetBlob(&MFT_ENUM_ADAPTER_LUID, bytes).ok()?;
            Some(a)
        });
        if MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), attributes.as_ref(), &mut list, &mut count).is_err() || list.is_null() {
            return Vec::new();
        }
        let found = (0..count as usize).filter_map(|i| (*list.add(i)).take()).collect();
        CoTaskMemFree(Some(list as *const _));
        found
    }
}

fn process_output(transform: &IMFTransform, sample: Option<IMFSample>) -> Result<Option<IMFSample>> {
    let mut out = MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(sample), ..Default::default() };
    let mut status = 0;
    unsafe {
        let result = transform.ProcessOutput(0, std::slice::from_mut(&mut out), &mut status);
        let sample = ManuallyDrop::take(&mut out.pSample);
        ManuallyDrop::drop(&mut out.pEvents);
        result.map(|()| sample)
    }
}

fn read(sample: &IMFSample) -> Result<Vec<u8>> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut data, mut len) = (std::ptr::null_mut(), 0);
        buffer.Lock(&mut data, None, Some(&mut len))?;
        let bytes = std::slice::from_raw_parts(data, len as usize).to_vec();
        buffer.Unlock()?;
        Ok(bytes)
    }
}

/// Раскодированный кадр NV12: слой текстуры видеокарты.
pub struct Picture {
    pub texture: ID3D11Texture2D,
    pub slice: u32,
    /// Пока жив образец, декодер не перезапишет текстуру.
    _sample: IMFSample,
}

pub struct Decoder {
    gpu: Gpu,
    transform: IMFTransform,
    /// Полный размер кадра декодера и шаг строки, если считает процессор.
    coded: (u32, u32),
    upload: Option<ID3D11Texture2D>,
}

impl Decoder {
    pub fn new(gpu: &Gpu, size: (u32, u32), fps: u32) -> Result<Self> {
        unsafe {
            let transform: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
            let attributes = transform.GetAttributes()?;
            attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
            if attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0 {
                let on = manager(gpu).and_then(|m| transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, m.as_raw() as usize));
                if let Err(e) = on {
                    log::info!("видео раскодирует процессор: {e}");
                }
            }
            transform.SetInputType(0, &video_type(&MFVideoFormat_H264, size, fps)?, 0)?;
            let mut decoder = Self { gpu: gpu.clone(), transform, coded: size, upload: None };
            decoder.choose_output()?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(decoder)
        }
    }

    fn choose_output(&mut self) -> Result<()> {
        unsafe {
            for i in 0.. {
                let t = self.transform.GetOutputAvailableType(0, i)?;
                if t.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    self.transform.SetOutputType(0, &t, 0)?;
                    let size = t.GetUINT64(&MF_MT_FRAME_SIZE)?;
                    self.coded = ((size >> 32) as u32, size as u32);
                    self.upload = None;
                    return Ok(());
                }
            }
        }
        unreachable!()
    }

    /// Раскодировать кадр; возвращает последнюю готовую картинку.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut to = std::ptr::null_mut();
            buffer.Lock(&mut to, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), to, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            self.transform.ProcessInput(0, &sample, 0)?;
        }
        let mut last = None;
        loop {
            let info = unsafe { self.transform.GetOutputStreamInfo(0)? };
            let sample = if info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 != 0 {
                None
            } else {
                unsafe {
                    let s = MFCreateSample()?;
                    s.AddBuffer(&MFCreateMemoryBuffer(info.cbSize)?)?;
                    Some(s)
                }
            };
            match process_output(&self.transform, sample) {
                Ok(Some(s)) => last = Some(self.picture(s)?),
                Ok(None) => return Ok(last),
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(last),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.choose_output()?,
                Err(e) => return Err(e),
            }
        }
    }

    fn picture(&mut self, sample: IMFSample) -> Result<Picture> {
        unsafe {
            if let Ok(dxgi) = sample.GetBufferByIndex(0)?.cast::<IMFDXGIBuffer>() {
                let mut raw = std::ptr::null_mut();
                dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
                return Ok(Picture { texture: ID3D11Texture2D::from_raw(raw), slice: dxgi.GetSubresourceIndex()?, _sample: sample });
            }
            // Декодер на процессоре: загружаем кадр в видеопамять сами.
            let data = read(&sample)?;
            let (w, h) = self.coded;
            if data.len() < (w * h * 3 / 2) as usize {
                return Err(Error::new(E_FAIL, "неполный кадр"));
            }
            let texture = match &self.upload {
                Some(t) => t.clone(),
                None => self.upload.insert(self.gpu.texture((w, h), DXGI_FORMAT_NV12, D3D11_BIND_SHADER_RESOURCE)?).clone(),
            };
            self.gpu.context.UpdateSubresource(&texture, 0, None, data.as_ptr() as *const _, w, 0);
            Ok(Picture { texture, slice: 0, _sample: sample })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::gpu::Converter;
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    const SIZE: (u32, u32) = (1366, 768);

    /// Кадр: слева один цвет, справа другой.
    fn frame(gpu: &Gpu, left: [u8; 4], right: [u8; 4]) -> ID3D11Texture2D {
        let t = gpu.texture(SIZE, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).unwrap();
        let data: Vec<u8> = (0..SIZE.0 * SIZE.1).flat_map(|i| if i % SIZE.0 < SIZE.0 / 2 { left } else { right }).collect();
        unsafe { gpu.context.UpdateSubresource(&t, 0, None, data.as_ptr() as *const _, SIZE.0 * 4, 0) };
        t
    }

    fn pixel(gpu: &Gpu, t: &ID3D11Texture2D, x: u32, y: u32) -> [u8; 4] {
        let s = gpu.texture_with(SIZE, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_FLAG(0), D3D11_USAGE_STAGING, D3D11_CPU_ACCESS_READ.0 as u32).unwrap();
        unsafe {
            gpu.context.CopyResource(&s, t);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            gpu.context.Map(&s, 0, D3D11_MAP_READ, 0, Some(&mut map)).unwrap();
            let p = (map.pData as *const u8).add((y * map.RowPitch + x * 4) as usize);
            let v = [*p, *p.add(1), *p.add(2), *p.add(3)];
            gpu.context.Unmap(&s, 0);
            v
        }
    }

    fn close(a: [u8; 4], b: [u8; 4]) -> bool {
        a.iter().zip(b).take(3).all(|(x, y)| x.abs_diff(y) <= 6)
    }

    fn round_trip(gpu: &Gpu, mut encoder: Encoder) {
        let mut decoder = Decoder::new(gpu, SIZE, 60).unwrap();
        let (to_nv12, to_rgb) = (Converter::new(gpu, SIZE, false).unwrap(), Converter::new(gpu, SIZE, true).unwrap());
        let canvas = gpu.texture(SIZE, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET).unwrap();
        let colors = [[250, 250, 250, 255], [20, 20, 20, 255], [40, 60, 200, 255], [180, 90, 30, 255]];
        let mut shown = 0;
        for i in 0..40usize {
            let (left, right) = (colors[i / 10], colors[(i / 10 + 1) % 4]);
            let nv12 = gpu.texture(SIZE, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET).unwrap();
            to_nv12.run(&frame(gpu, left, right), 0, &nv12).unwrap();
            for p in encoder.encode(&nv12, i == 0).unwrap() {
                if let Some(picture) = decoder.decode(&p.data).unwrap() {
                    to_rgb.run(&picture.texture, picture.slice, &canvas).unwrap();
                    shown += 1;
                }
            }
            if i % 10 == 9 {
                let (a, b) = (pixel(gpu, &canvas, 100, 760), pixel(gpu, &canvas, 1300, 5));
                assert!(close(a, left) && close(b, right), "кадр {i}: {a:?} {b:?} вместо {left:?} {right:?}");
            }
        }
        assert!(shown >= 38, "декодер задерживает кадры: показано {shown} из 40");
    }

    /// На сборочных серверах вместо видеокарты программная замена без видеоблока.
    fn gpu() -> Option<Gpu> {
        init_thread();
        Gpu::new(None)
            .and_then(|g| g.device.cast::<ID3D11VideoDevice>().map(|_| g))
            .inspect_err(|e| eprintln!("пропуск: нет подходящей видеокарты ({e})"))
            .ok()
    }

    #[test]
    fn picture_survives_hardware_codec() {
        let Some(gpu) = gpu() else { return };
        let encoder = Encoder::new(&gpu, None, SIZE, 60, 12_000_000).unwrap();
        eprintln!("аппаратный кодек: {}", encoder.hardware);
        round_trip(&gpu, encoder);
    }

    #[test]
    fn picture_survives_software_codec() {
        let Some(gpu) = gpu() else { return };
        let transform = unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER).unwrap() };
        round_trip(&gpu, Encoder::setup(&gpu, transform, false, SIZE, 60, 12_000_000).unwrap());
    }
}
