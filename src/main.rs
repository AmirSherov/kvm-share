#![windows_subsystem = "windows"]

use std::path::PathBuf;
use std::process::ExitCode;

use kvm_share::config::{Config, from_hex, to_hex};
use kvm_share::hub::Hub;
use kvm_share::transport::Identity;
use kvm_share::win::{Windows, system};
use kvm_share::{gui, logger, net};

const HELP: &str = "KVM Share — одна мышь и клавиатура на два компьютера.

--minimized            запустить свёрнутым в трей
--config-dir <папка>   хранить настройки в другой папке
--version              показать версию";

#[derive(Default)]
struct Args {
    minimized: bool,
    replace: bool,
    log_input: bool,
    dir: Option<PathBuf>,
}

fn main() -> ExitCode {
    let mut args = Args::default();
    let mut list = std::env::args_os().skip(1);
    while let Some(a) = list.next() {
        match a.to_string_lossy().as_ref() {
            "--minimized" => args.minimized = true,
            "--replace" => args.replace = true,
            // Для отладки: управляемая копия пишет ввод в журнал и не выполняет его.
            "--log-input" => args.log_input = true,
            "--config-dir" => args.dir = list.next().map(PathBuf::from),
            "--allow-firewall" => return if system::allow_firewall() { ExitCode::SUCCESS } else { ExitCode::FAILURE },
            "--version" => {
                system::message_box(concat!("KVM Share ", env!("CARGO_PKG_VERSION")));
                return ExitCode::SUCCESS;
            }
            _ => {
                system::message_box(HELP);
                return ExitCode::FAILURE;
            }
        }
    }

    let log_dir = args.dir.clone().unwrap_or_else(logger::default_dir);
    let dir = args.dir.clone().unwrap_or_else(Config::default_dir);
    if !system::claim_instance(&dir, args.replace) {
        return ExitCode::SUCCESS;
    }
    logger::init(&log_dir);
    log::info!("запуск, версия {}", env!("CARGO_PKG_VERSION"));

    let mut config = Config::load(&dir);
    let identity = match load_identity(&mut config, &dir) {
        Ok(i) => i,
        Err(e) => {
            log::error!("ключ: {e}");
            system::message_box(&format!("Не удалось подготовить ключ шифрования: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let hub = Hub::new(dir.clone(), config, identity);
    let mut platform = Windows::start(&hub, true);
    if args.log_input {
        platform = platform.log_input_only();
    }
    hub.set_platform(Box::new(platform));
    net::start(&hub);
    system::listen_for_show(&dir);

    if args.minimized {
        system::wait_for_show();
    }
    let mut told = false;
    loop {
        if let Err(e) = gui::run(&hub) {
            // Без OpenGL окно не открыть, но сама работа от него не зависит.
            log::error!("окно не открылось: {e}");
            system::message_box(
                "Не удалось открыть окно программы: видеодрайвер не поддерживает OpenGL.\n\n\
                 KVM Share продолжит работать в фоне, значок находится в трее.",
            );
        } else if !std::mem::replace(&mut told, true) {
            hub.notify("KVM Share работает в фоне", "Открыть окно или выйти можно через значок в трее");
        }
        system::wait_for_show();
    }
}

/// Ключ этого ПК: из настроек или новый.
fn load_identity(config: &mut Config, dir: &std::path::Path) -> std::io::Result<Identity> {
    let saved = from_hex(&config.secret).and_then(|s| system::unprotect(&s)).filter(|s| s.len() == 64);
    if let Some(bytes) = saved {
        return Ok(Identity { private: bytes[..32].to_vec(), public: bytes[32..].to_vec() });
    }
    let identity = Identity::generate()?;
    let sealed = system::protect(&[&identity.private[..], &identity.public[..]].concat())
        .ok_or_else(|| std::io::Error::other("Windows отказалась зашифровать ключ"))?;
    config.secret = to_hex(&sealed);
    // Второй ПК знал старый ключ, поэтому сопряжение придётся повторить.
    config.peer = None;
    config.save(dir)?;
    Ok(identity)
}
