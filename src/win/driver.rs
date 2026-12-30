//! Драйвер виртуального монитора: установка и удаление.
//!
//! Создать в Windows настоящий монитор может только драйвер. Внутри программы
//! лежит подписанный Virtual Display Driver (MIT, `assets/vdd`); ставится он по
//! просьбе пользователя отдельным запуском этой же программы от администратора.

use std::path::{Path, PathBuf};
use std::{fs, thread};
use std::time::Duration;

use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::Properties::{DEVPKEY_Device_DriverInfPath, DEVPROPTYPE};
use windows::Win32::Foundation::*;
use windows::Win32::System::Registry::*;
use windows::core::{Error, HSTRING, PCWSTR, Result, w};

const DLL: &[u8] = include_bytes!("../../assets/vdd/MttVDD.dll");
const INF: &[u8] = include_bytes!("../../assets/vdd/MttVDD.inf");
const CAT: &[u8] = include_bytes!("../../assets/vdd/MttVDD.cat");
const SETTINGS: &str = include_str!("../../assets/vdd/vdd_settings.xml");

const HARDWARE_ID: PCWSTR = w!("Root\\MttVDD");
/// Отсюда драйвер узнаёт папку с настройками.
const KEY: PCWSTR = w!("SOFTWARE\\MikeTheTech\\VirtualDisplayDriver");

/// Разрешения, которые монитор умеет всегда; экран второго ПК добавляется к ним.
const COMMON: [(u32, u32); 40] = [
    (1024, 768), (1280, 720), (1280, 800), (1280, 1024), (1360, 768), (1366, 768), (1440, 900), (1536, 864),
    (1600, 900), (1600, 1200), (1680, 1050), (1920, 1080), (1920, 1200), (1920, 1280), (2048, 1152), (2160, 1440),
    (2240, 1400), (2256, 1504), (2400, 1600), (2496, 1664), (2560, 1080), (2560, 1440), (2560, 1600), (2736, 1824),
    (2880, 1620), (2880, 1800), (2880, 1920), (3000, 2000), (3072, 1920), (3200, 1800), (3200, 2000), (3240, 2160),
    (3440, 1440), (3456, 2160), (3840, 1600), (3840, 2160), (3840, 2400), (1080, 1920), (1200, 1920), (1440, 2560),
];

fn settings_dir() -> PathBuf {
    std::env::var_os("ProgramData").map_or_else(|| "C:\\ProgramData".into(), PathBuf::from).join("KVM Share").join("display")
}

fn settings_xml(extra: Option<(u32, u32)>) -> String {
    let between = |text: &str, tag: &str, body: &str| {
        let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
        match (text.find(&open), text.find(&close)) {
            (Some(a), Some(b)) => format!("{}{body}{}", &text[..a + open.len()], &text[b..]),
            _ => text.to_string(),
        }
    };
    let mut sizes = COMMON.to_vec();
    sizes.extend(extra.filter(|e| !COMMON.contains(e)));
    let list: String = sizes
        .iter()
        .map(|(w, h)| format!("\n<resolution><width>{w}</width><height>{h}</height><refresh_rate>60</refresh_rate></resolution>"))
        .collect();
    between(&between(SETTINGS, "resolutions", &list), "global", "")
}

/// Драйвер установили мы, а не другая программа: только его и можно менять.
pub fn is_ours() -> bool {
    registry_dir().is_some_and(|d| d.eq_ignore_ascii_case(&settings_dir().to_string_lossy()))
}

fn registry_dir() -> Option<String> {
    let mut buffer = [0u16; 512];
    let mut size = size_of_val(&buffer) as u32;
    let result = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, KEY, w!("VDDPATH"), RRF_RT_REG_SZ, None, Some(buffer.as_mut_ptr() as *mut _), Some(&mut size))
    };
    let len = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    (result == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&buffer[..len]))
}

struct Devices(HDEVINFO);

impl Drop for Devices {
    fn drop(&mut self) {
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

fn blank() -> SP_DEVINFO_DATA {
    SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() }
}

fn wide(bytes: &[u8]) -> String {
    let text: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|c| *c != 0).collect();
    String::from_utf16_lossy(&text)
}

impl Devices {
    /// Все устройства класса «Видеоадаптеры», включая неактивные.
    fn all() -> Result<Self> {
        unsafe { SetupDiGetClassDevsW(Some(&GUID_DEVCLASS_DISPLAY), None, None, SETUP_DI_GET_CLASS_DEVS_FLAGS(0)) }.map(Self)
    }
    fn ours(&self) -> Vec<SP_DEVINFO_DATA> {
        let mut found = Vec::new();
        let mut data = blank();
        for i in 0.. {
            if unsafe { SetupDiEnumDeviceInfo(self.0, i, &mut data) }.is_err() {
                break;
            }
            let mut buffer = [0u8; 512];
            let read = unsafe { SetupDiGetDeviceRegistryPropertyW(self.0, &data, SPDRP_HARDWAREID, None, Some(&mut buffer), None) };
            if read.is_ok() && wide(&buffer).eq_ignore_ascii_case("Root\\MttVDD") {
                found.push(data);
            }
        }
        found
    }
    fn create(&self) -> Result<SP_DEVINFO_DATA> {
        let mut data = blank();
        let id: Vec<u8> = "Root\\MttVDD\0\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        unsafe {
            SetupDiCreateDeviceInfoW(self.0, w!("Display"), &GUID_DEVCLASS_DISPLAY, None, None, DICD_GENERATE_ID, Some(&mut data))?;
            SetupDiSetDeviceRegistryPropertyW(self.0, &mut data, SPDRP_HARDWAREID, Some(&id))?;
            SetupDiCallClassInstaller(DIF_REGISTERDEVICE, self.0, Some(&data))?;
        }
        Ok(data)
    }
    fn remove(&self, data: &SP_DEVINFO_DATA) -> Result<()> {
        unsafe { DiUninstallDevice(HWND::default(), self.0, data, 0, None) }
    }
    /// Перезапустить, чтобы драйвер перечитал настройки.
    fn restart(&self, data: &SP_DEVINFO_DATA) -> Result<()> {
        for state in [DICS_DISABLE, DICS_ENABLE] {
            let params = SP_PROPCHANGE_PARAMS {
                ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                    cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                    InstallFunction: DIF_PROPERTYCHANGE,
                },
                StateChange: state,
                Scope: DICS_FLAG_GLOBAL,
                HwProfile: 0,
            };
            unsafe {
                SetupDiSetClassInstallParamsW(self.0, Some(data), Some(&params.ClassInstallHeader), size_of_val(&params) as u32)?;
                SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, self.0, Some(data))?;
            }
            thread::sleep(Duration::from_millis(300));
        }
        Ok(())
    }
    fn inf(&self, data: &SP_DEVINFO_DATA) -> Option<String> {
        let (mut buffer, mut kind) = ([0u8; 512], DEVPROPTYPE::default());
        unsafe { SetupDiGetDevicePropertyW(self.0, data, &DEVPKEY_Device_DriverInfPath, &mut kind, Some(&mut buffer), None, 0) }.ok()?;
        Some(wide(&buffer)).filter(|s| !s.is_empty())
    }
}

fn save_settings(extra: Option<(u32, u32)>) -> Result<()> {
    let dir = settings_dir();
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("vdd_settings.xml"), settings_xml(extra))?;
    let value: Vec<u8> = dir.to_string_lossy().encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    unsafe {
        let mut key = HKEY::default();
        RegCreateKeyW(HKEY_LOCAL_MACHINE, KEY, &mut key).ok()?;
        let result = RegSetValueExW(key, w!("VDDPATH"), None, REG_SZ, Some(&value));
        let _ = RegCloseKey(key);
        result.ok()
    }
}

/// Установить драйвер или добавить разрешение к установленному. Нужны права администратора.
pub fn install(size: Option<(u32, u32)>) -> Result<()> {
    let devices = Devices::all()?;
    let existing = devices.ours();
    if !existing.is_empty() && !is_ours() {
        return Ok(()); // драйвер от другой программы: пользуемся, но не трогаем
    }
    save_settings(size)?;
    if let Some(device) = existing.first() {
        return devices.restart(device);
    }

    // Новая папка со случайным именем: подменить файлы заранее нельзя.
    let mut salt = [0u8; 8];
    getrandom::fill(&mut salt).map_err(|_| Error::from(E_FAIL))?;
    let temp = std::env::temp_dir().join(format!("kvm-share-{:016x}", u64::from_le_bytes(salt)));
    fs::create_dir(&temp)?;
    let result = install_from(&devices, &temp);
    let _ = fs::remove_dir_all(&temp);
    if result.is_err() {
        forget_settings();
    }
    result
}

fn install_from(devices: &Devices, dir: &Path) -> Result<()> {
    for (name, data) in [("MttVDD.dll", DLL), ("MttVDD.inf", INF), ("MttVDD.cat", CAT)] {
        fs::write(dir.join(name), data)?;
    }
    let device = devices.create()?;
    let inf = HSTRING::from(dir.join("MttVDD.inf").as_os_str());
    let result = unsafe { UpdateDriverForPlugAndPlayDevicesW(None, HARDWARE_ID, &inf, INSTALLFLAG_FORCE, None) };
    if result.is_err() {
        let _ = devices.remove(&device);
    }
    result
}

fn forget_settings() {
    let _ = fs::remove_dir_all(settings_dir());
    unsafe {
        let _ = RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, KEY, w!("VDDPATH"));
    }
}

/// Удалить монитор, драйвер и его настройки. Нужны права администратора.
pub fn uninstall() -> Result<()> {
    if !is_ours() {
        return Ok(());
    }
    let devices = Devices::all()?;
    for device in devices.ours() {
        let inf = devices.inf(&device);
        devices.remove(&device)?;
        if let Some(inf) = inf {
            const SUOI_FORCEDELETE: u32 = 1;
            let _ = unsafe { SetupUninstallOEMInfW(&HSTRING::from(inf), SUOI_FORCEDELETE, None) };
        }
    }
    forget_settings();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_list_every_resolution_once() {
        let xml = settings_xml(Some((2944, 1840)));
        assert_eq!(xml.matches("<width>2944</width>").count(), 1);
        assert_eq!(xml.matches("<width>1920</width><height>1080</height>").count(), 1);
        assert_eq!(xml.matches("<resolution>").count(), COMMON.len() + 1);
        assert_eq!(xml.matches("</resolution>").count(), COMMON.len() + 1);
        assert!(!xml.contains("<g_refresh_rate>") && xml.contains("<HardwareCursor>true</HardwareCursor>"));
        assert_eq!(settings_xml(Some((1920, 1080))), settings_xml(None));
    }
}
