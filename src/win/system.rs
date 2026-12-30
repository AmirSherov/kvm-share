//! Мелкие системные вещи: автозапуск, брандмауэр, права, единственный экземпляр.

use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::*;
use windows::Win32::Security::Cryptography::*;
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use crate::hub::Hub;

const RULE: &str = "KVM Share";
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");

// ---------------------------------------------------------------- окно

static MAIN_WINDOW: AtomicIsize = AtomicIsize::new(0);

pub fn set_main_window(hwnd: isize) {
    MAIN_WINDOW.store(hwnd, Ordering::SeqCst);
}

fn main_window() -> Option<HWND> {
    let raw = MAIN_WINDOW.load(Ordering::SeqCst);
    (raw != 0).then_some(HWND(raw as *mut c_void))
}

static SHOW: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// Вывести окно вперёд или попросить главный поток открыть его.
pub fn show_main_window() {
    if let Some(w) = main_window() {
        unsafe {
            if IsIconic(w).as_bool() {
                let _ = ShowWindow(w, SW_RESTORE);
            }
            let _ = SetForegroundWindow(w);
        }
    } else {
        *SHOW.0.lock().unwrap() = true;
        SHOW.1.notify_all();
    }
}

/// Ждать, пока окно снова понадобится.
pub fn wait_for_show() {
    let mut wanted = SHOW.0.lock().unwrap();
    while !*wanted {
        wanted = SHOW.1.wait(wanted).unwrap();
    }
    *wanted = false;
}

pub fn message_box(text: &str) {
    unsafe { MessageBoxW(None, &HSTRING::from(text), w!("KVM Share"), MB_OK | MB_ICONINFORMATION) };
}

/// Корректно завершить программу: вернуть ввод, закрыть связь, убрать значок.
pub fn quit(hub: &Arc<Hub>) {
    hub.stop();
    super::tray::remove();
    std::process::exit(0);
}

pub fn lock_screen() {
    let _ = unsafe { LockWorkStation() };
}

// ---------------------------------------------------------------- единственный экземпляр

fn instance_name(kind: &str, dir: &Path) -> HSTRING {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    dir.to_string_lossy().to_lowercase().hash(&mut h);
    HSTRING::from(format!("Local\\kvm-share-{kind}-{:016x}", h.finish()))
}

/// `false` — программа уже запущена; её окно выведено на передний план.
pub fn claim_instance(dir: &Path, wait: bool) -> bool {
    let name = instance_name("mutex", dir);
    for _ in 0..if wait { 40 } else { 1 } {
        unsafe {
            match CreateMutexW(None, false, &name) {
                // Мьютекс не закрываем: он живёт, пока жив процесс.
                Ok(_) if GetLastError() != ERROR_ALREADY_EXISTS => return true,
                Ok(handle) => {
                    let _ = CloseHandle(handle);
                }
                Err(_) => {}
            }
        }
        if wait {
            thread::sleep(Duration::from_millis(150));
        }
    }
    unsafe {
        if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, &instance_name("show", dir)) {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = SetEvent(event);
        }
    }
    false
}

/// Ждать просьбы показать окно от повторно запущенной копии.
pub fn listen_for_show(dir: &Path) {
    let name = instance_name("show", dir);
    thread::spawn(move || unsafe {
        let Ok(event) = CreateEventW(None, false, false, &name) else { return };
        while WaitForSingleObject(event, INFINITE) == WAIT_OBJECT_0 {
            show_main_window();
        }
    });
}

// ---------------------------------------------------------------- автозапуск

fn exe() -> PathBuf {
    std::env::current_exe().unwrap_or_default()
}

fn autostart_command() -> String {
    format!("\"{}\" --minimized", exe().display())
}

pub fn autostart_enabled() -> bool {
    let mut buffer = [0u16; 1024];
    let mut size = size_of_val(&buffer) as u32;
    let result = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, w!("KVM Share"), RRF_RT_REG_SZ, None, Some(buffer.as_mut_ptr() as *mut _), Some(&mut size))
    };
    let len = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    result == ERROR_SUCCESS && String::from_utf16_lossy(&buffer[..len]).eq_ignore_ascii_case(&autostart_command())
}

pub fn set_autostart(on: bool) -> Result<(), String> {
    unsafe {
        let mut key = HKEY::default();
        RegCreateKeyW(HKEY_CURRENT_USER, RUN_KEY, &mut key).ok().map_err(|e| e.message())?;
        let result = if on {
            let value: Vec<u8> = autostart_command().encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
            RegSetValueExW(key, w!("KVM Share"), None, REG_SZ, Some(&value))
        } else {
            match RegDeleteValueW(key, w!("KVM Share")) {
                ERROR_FILE_NOT_FOUND => ERROR_SUCCESS,
                other => other,
            }
        };
        let _ = RegCloseKey(key);
        result.ok().map_err(|e| e.message())
    }
}

// ---------------------------------------------------------------- права и брандмауэр

pub fn is_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut info = TOKEN_ELEVATION::default();
        let mut size = 0;
        let ok = GetTokenInformation(token, TokenElevation, Some(&mut info as *mut _ as *mut _), size_of::<TOKEN_ELEVATION>() as u32, &mut size);
        let _ = CloseHandle(token);
        ok.is_ok() && info.TokenIsElevated != 0
    }
}

/// Запустить себя от имени администратора. `false` — пользователь отказался.
pub fn run_elevated(args: &str) -> bool {
    let result = unsafe {
        ShellExecuteW(None, w!("runas"), &HSTRING::from(exe().as_os_str()), &HSTRING::from(args), None, SW_SHOWNORMAL)
    };
    result.0 as isize > 32
}

/// Запустить себя от администратора и дождаться результата.
pub fn run_elevated_and_wait(args: &str) -> Result<(), String> {
    let (file, args) = (HSTRING::from(exe().as_os_str()), HSTRING::from(args));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        if let Err(e) = ShellExecuteExW(&mut info) {
            let refused = e.code() == ERROR_CANCELLED.to_hresult();
            return Err(if refused { "нет разрешения администратора".into() } else { e.message() });
        }
        let mut code = 0;
        WaitForSingleObject(info.hProcess, INFINITE);
        let read = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        read.map_err(|e| e.message())?;
        if code == 0 { Ok(()) } else { Err(format!("{} (0x{code:08X})", windows::core::HRESULT(code as i32).message())) }
    }
}

fn netsh(args: &[&str]) -> Option<String> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new("netsh")
        .args(["advfirewall", "firewall"])
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase())
}

/// Есть ли правило именно для этого .exe: одноимённое могло остаться от
/// старой версии или от копии в другой папке.
pub fn firewall_allowed() -> bool {
    // Кириллица в пути приходит в кодировке консоли, сверяем только ASCII.
    let ascii = |s: &str| s.chars().filter(|c| c.is_ascii_graphic()).collect::<String>();
    let wanted = ascii(&exe().display().to_string().to_lowercase());
    netsh(&["show", "rule", &format!("name={RULE}"), "dir=in", "verbose"]).is_some_and(|out| out.lines().any(|l| ascii(l).ends_with(&wanted)))
}

/// Разрешить входящие подключения из локальной сети. Нужны права администратора.
pub fn allow_firewall() -> bool {
    let program = format!("program={}", exe().display());
    // Отказ в окне Windows создаёт запрещающее правило для нашей программы,
    // и оно сильнее разрешающего — убираем правила только на свой .exe.
    netsh(&["delete", "rule", "name=all", "dir=in", &program]);
    netsh(&[
        "add",
        "rule",
        &format!("name={RULE}"),
        "dir=in",
        "action=allow",
        &program,
        "enable=yes",
        "profile=any",
        "remoteip=localsubnet",
    ])
    .is_some()
}

// ---------------------------------------------------------------- прочее

pub fn open_path(path: &Path) {
    unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(path.as_os_str()), None, None, SW_SHOWNORMAL) };
}

/// Показать файл в Проводнике.
pub fn reveal(path: &Path) {
    let _ = Command::new("explorer").raw_arg(format!("/select,\"{}\"", path.display())).spawn();
}

/// Зашифровать ключ так, чтобы прочитать его мог только этот пользователь.
pub fn protect(data: &[u8]) -> Option<Vec<u8>> {
    crypt(data, |input, output| unsafe { CryptProtectData(input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, output) })
}

pub fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
    crypt(data, |input, output| unsafe { CryptUnprotectData(input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, output) })
}

fn crypt(
    data: &[u8],
    f: impl FnOnce(*const CRYPT_INTEGER_BLOB, *mut CRYPT_INTEGER_BLOB) -> windows::core::Result<()>,
) -> Option<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB::default();
    f(&input, &mut output).ok()?;
    unsafe {
        let result = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData as *mut _)));
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_round_trip() {
        let sealed = protect(b"secret").unwrap();
        assert_ne!(sealed, b"secret");
        assert_eq!(unprotect(&sealed).unwrap(), b"secret");
        assert!(unprotect(b"garbage").is_none());
    }
}
