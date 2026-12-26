//! Файлы второго ПК как объект буфера обмена.
//!
//! Проводник получает список файлов и потоки `IStream`, а само содержимое
//! читается по сети только в момент вставки — с обычным окном копирования
//! Windows, отменой и вопросами о замене.

// Указатели в методах COM приходят от Windows и действительны по контракту.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::UI::Shell::*;
use windows::core::{BOOL, HRESULT, Ref, Result, implement, w};

use crate::hub::Hub;
use crate::proto::Entry;
use crate::transfer::{RangeReader, fetch_manifest, safe_path};

/// Имя внутри FILEDESCRIPTORW ограничено MAX_PATH вместе с нулём.
const MAX_NAME: usize = 259;

pub fn global(bytes: &[u8]) -> Result<HGLOBAL> {
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let to = GlobalLock(handle) as *mut u8;
        if to.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), to, bytes.len());
        let _ = GlobalUnlock(handle);
        Ok(handle)
    }
}

struct Formats {
    descriptor: u16,
    contents: u16,
    effect: u16,
}

fn formats() -> &'static Formats {
    static FORMATS: OnceLock<Formats> = OnceLock::new();
    FORMATS.get_or_init(|| unsafe {
        Formats {
            descriptor: RegisterClipboardFormatW(w!("FileGroupDescriptorW")) as u16,
            contents: RegisterClipboardFormatW(w!("FileContents")) as u16,
            effect: RegisterClipboardFormatW(w!("Preferred DropEffect")) as u16,
        }
    })
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
pub struct RemoteFiles {
    hub: Arc<Hub>,
    offer: u64,
    /// (номер файла у отправителя, описание)
    entries: Mutex<Option<Vec<(u32, Entry)>>>,
    busy: AtomicBool,
}

impl RemoteFiles {
    pub fn create(hub: Arc<Hub>, offer: u64) -> IDataObject {
        Self { hub, offer, entries: Mutex::new(None), busy: AtomicBool::new(false) }.into()
    }

    fn load(&self) -> Result<()> {
        if self.entries.lock().unwrap().is_some() {
            return Ok(());
        }
        let list = fetch_manifest(&self.hub, self.offer, None).map_err(|e| {
            log::warn!("вставка файлов: {e}");
            self.hub.notify("Не удалось вставить файлы", &e.to_string());
            windows::core::Error::from(E_FAIL)
        })?;
        let total = list.len();
        let list: Vec<_> = (0u32..)
            .zip(list)
            .filter(|(_, e)| safe_path(&e.path).is_some() && e.path.encode_utf16().count() <= MAX_NAME)
            .collect();
        if list.len() < total {
            let text = format!("Пропущено файлов со слишком длинным или недопустимым именем: {}", total - list.len());
            self.hub.notify("Вставлены не все файлы", &text);
        }
        *self.entries.lock().unwrap() = Some(list);
        Ok(())
    }

    fn descriptor(&self) -> Result<HGLOBAL> {
        self.load()?;
        let entries = self.entries.lock().unwrap();
        let list = entries.as_deref().unwrap_or_default();
        let mut bytes = Vec::with_capacity(4 + list.len() * size_of::<FILEDESCRIPTORW>());
        bytes.extend_from_slice(&(list.len() as u32).to_le_bytes());
        for (_, e) in list {
            let flags = FD_ATTRIBUTES.0 | FD_FILESIZE.0 | FD_WRITESTIME.0 | FD_PROGRESSUI.0 | FD_UNICODE.0;
            let mut d = FILEDESCRIPTORW {
                dwFlags: flags as u32,
                dwFileAttributes: if e.dir { FILE_ATTRIBUTE_DIRECTORY.0 } else { FILE_ATTRIBUTE_NORMAL.0 },
                ftLastWriteTime: FILETIME { dwLowDateTime: e.mtime as u32, dwHighDateTime: (e.mtime >> 32) as u32 },
                nFileSizeHigh: (e.size >> 32) as u32,
                nFileSizeLow: e.size as u32,
                ..Default::default()
            };
            let mut name = [0u16; 260];
            for (to, c) in name.iter_mut().zip(e.path.replace('/', "\\").encode_utf16()) {
                *to = c;
            }
            d.cFileName = name;
            let raw = unsafe { std::slice::from_raw_parts(&d as *const _ as *const u8, size_of::<FILEDESCRIPTORW>()) };
            bytes.extend_from_slice(raw);
        }
        global(&bytes)
    }

    fn stream(&self, index: i32) -> Result<IStream> {
        self.load()?;
        let entries = self.entries.lock().unwrap();
        let (index, entry) = usize::try_from(index)
            .ok()
            .and_then(|i| entries.as_deref().unwrap_or_default().get(i))
            .ok_or(DV_E_LINDEX)?;
        let reader = RangeReader::new(self.hub.clone(), self.offer, *index, entry.size);
        Ok(RemoteStream { reader: Mutex::new(reader), source: (self.hub.clone(), self.offer, *index) }.into())
    }

    fn supports(&self, format: *const FORMATETC) -> HRESULT {
        let Some(f) = (unsafe { format.as_ref() }) else { return E_POINTER };
        let known = formats();
        let tymed = if f.cfFormat == known.contents {
            TYMED_ISTREAM
        } else if f.cfFormat == known.descriptor || f.cfFormat == known.effect {
            TYMED_HGLOBAL
        } else {
            return DV_E_FORMATETC;
        };
        if f.tymed & tymed.0 as u32 == 0 { DV_E_TYMED } else { S_OK }
    }
}

impl IDataObject_Impl for RemoteFiles_Impl {
    fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
        self.supports(format).ok()?;
        let f = unsafe { &*format };
        let known = formats();
        let mut medium = STGMEDIUM::default();
        if f.cfFormat == known.contents {
            medium.tymed = TYMED_ISTREAM.0 as u32;
            medium.u.pstm = ManuallyDrop::new(Some(self.stream(f.lindex)?));
        } else {
            medium.tymed = TYMED_HGLOBAL.0 as u32;
            const COPY: u32 = 1;
            medium.u.hGlobal =
                if f.cfFormat == known.descriptor { self.descriptor()? } else { global(&COPY.to_le_bytes())? };
        }
        Ok(medium)
    }
    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        self.supports(format)
    }
    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        if let Some(out) = unsafe { out.as_mut() } {
            out.ptd = std::ptr::null_mut();
        }
        DATA_S_SAMEFORMATETC
    }
    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        // Проводник сообщает сюда итог вставки; нам он не нужен.
        Err(E_NOTIMPL.into())
    }
    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let known = formats();
        let item = |format, tymed: TYMED| FORMATETC {
            cfFormat: format,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: tymed.0 as u32,
        };
        let list = [
            item(known.descriptor, TYMED_HGLOBAL),
            item(known.contents, TYMED_ISTREAM),
            item(known.effect, TYMED_HGLOBAL),
        ];
        unsafe { SHCreateStdEnumFmtEtc(&list) }
    }
    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// Разрешает Проводнику копировать в фоне, не подвешивая своё окно.
impl IDataObjectAsyncCapability_Impl for RemoteFiles_Impl {
    fn SetAsyncMode(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(true.into())
    }
    fn StartOperation(&self, _: Ref<IBindCtx>) -> Result<()> {
        self.busy.store(true, Ordering::Relaxed);
        Ok(())
    }
    fn InOperation(&self) -> Result<BOOL> {
        Ok(self.busy.load(Ordering::Relaxed).into())
    }
    fn EndOperation(&self, _: HRESULT, _: Ref<IBindCtx>, _: u32) -> Result<()> {
        self.busy.store(false, Ordering::Relaxed);
        Ok(())
    }
}

#[implement(IStream)]
struct RemoteStream {
    reader: Mutex<RangeReader>,
    source: (Arc<Hub>, u64, u32),
}

impl RemoteStream {
    fn fill(&self, out: &mut [u8]) -> Result<usize> {
        self.reader.lock().unwrap().read(out).map_err(|e| {
            log::warn!("вставка файла прервана: {e}");
            STG_E_READFAULT.into()
        })
    }
}

impl ISequentialStream_Impl for RemoteStream_Impl {
    fn Read(&self, to: *mut c_void, size: u32, read: *mut u32) -> HRESULT {
        if to.is_null() {
            return STG_E_INVALIDPOINTER;
        }
        let out = unsafe { std::slice::from_raw_parts_mut(to as *mut u8, size as usize) };
        match self.fill(out) {
            Ok(n) => {
                if let Some(read) = unsafe { read.as_mut() } {
                    *read = n as u32;
                }
                if n < size as usize { S_FALSE } else { S_OK }
            }
            Err(e) => e.code(),
        }
    }
    fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for RemoteStream_Impl {
    fn Seek(&self, shift: i64, origin: STREAM_SEEK, position: *mut u64) -> Result<()> {
        let mut reader = self.reader.lock().unwrap();
        let base = match origin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => reader.pos as i64,
            STREAM_SEEK_END => reader.size as i64,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let target = base.checked_add(shift).filter(|p| *p >= 0).ok_or(STG_E_INVALIDFUNCTION)?;
        reader.seek(target as u64);
        if let Some(p) = unsafe { position.as_mut() } {
            *p = target as u64;
        }
        Ok(())
    }
    fn SetSize(&self, _: u64) -> Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }
    fn CopyTo(&self, to: Ref<IStream>, size: u64, read: *mut u64, written: *mut u64) -> Result<()> {
        let to = to.ok()?;
        let mut buffer = vec![0u8; 256 * 1024];
        let mut total = 0u64;
        while total < size {
            let want = buffer.len().min((size - total) as usize);
            let n = self.fill(&mut buffer[..want])?;
            if n == 0 {
                break;
            }
            let mut done = 0u32;
            unsafe { to.Write(buffer.as_ptr() as *const _, n as u32, Some(&mut done)) }.ok()?;
            if done as usize != n {
                return Err(STG_E_MEDIUMFULL.into());
            }
            total += n as u64;
        }
        for out in [read, written] {
            if let Some(out) = unsafe { out.as_mut() } {
                *out = total;
            }
        }
        Ok(())
    }
    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }
    fn Revert(&self) -> Result<()> {
        Ok(())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn Stat(&self, out: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        let out = unsafe { out.as_mut() }.ok_or(STG_E_INVALIDPOINTER)?;
        *out = STATSTG { r#type: STGTY_STREAM.0 as u32, cbSize: self.reader.lock().unwrap().size, ..Default::default() };
        Ok(())
    }
    fn Clone(&self) -> Result<IStream> {
        let (hub, offer, index) = &self.source;
        let old = self.reader.lock().unwrap();
        let mut reader = RangeReader::new(hub.clone(), *offer, *index, old.size);
        reader.seek(old.pos);
        Ok(RemoteStream { reader: Mutex::new(reader), source: self.source.clone() }.into())
    }
}
