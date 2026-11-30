"""Иконка в трее.

Процесс запускается как консольное приложение — Windows создаёт под него
окно консоли автоматически. Просто прятать это окно (ShowWindow/SW_HIDE)
не помогает: процесс всё равно остаётся его "владельцем", и когда окно
закрывают (крестиком, из панели задач), Windows шлёт процессу
CTRL_CLOSE_EVENT и через несколько секунд убивает его целиком — вместе с
иконкой в трее. Обработчик этого события ненадёжен (особенно под Windows
Terminal), поэтому вместо попыток его "поймать" окно отсоединяется от
процесса совсем (FreeConsole) сразу при старте: окна не остаётся, и
закрывать становится нечего. Весь print() при этом уходит в лог-файл.

"Показать консоль" в трее открывает живой хвост этого лога в ОТДЕЛЬНОМ
процессе (PowerShell) — его можно закрывать как угодно, на саму программу
это не влияет, она всё это время работает независимо от него.
"""

import ctypes
import os
import subprocess
import sys
import threading
from pathlib import Path

from . import winapi as w


def _log_path():
    base = os.environ.get("LOCALAPPDATA") or os.path.expanduser("~")
    directory = Path(base) / "kvm-share"
    directory.mkdir(parents=True, exist_ok=True)
    return directory / "kvm.log"


def _icon_image_path():
    base = getattr(sys, "_MEIPASS", None)
    root = Path(base) if base else Path(__file__).resolve().parent.parent
    return root / "assets" / "icon.png"


def _detach_console(log_path):
    """Убрать окно консоли и перенаправить print() в лог-файл."""
    log = open(log_path, "a", encoding="utf-8", errors="replace", buffering=1)
    sys.stdout = log
    sys.stderr = log
    ctypes.windll.kernel32.FreeConsole()


def _open_log_window(log_path):
    """Открыть живой хвост лога в отдельном окне PowerShell.

    Это отдельный процесс: что бы с этим окном ни сделали (закрыли крестиком,
    Alt+F4, taskkill), на рабочий процесс kvm.exe это не влияет.
    """
    command = (
        "$Host.UI.RawUI.WindowTitle = 'KVM Share — журнал'; "
        f"Get-Content -Path '{log_path}' -Tail 200 -Wait -Encoding utf8"
    )
    subprocess.Popen(
        ["powershell", "-NoLogo", "-NoProfile", "-Command", command],
        creationflags=subprocess.CREATE_NEW_CONSOLE,
    )


def run_with_tray(instance, title):
    """Отсоединиться от консоли, запустить instance.run() в фоне и показать
    иконку в трее. Блокирует вызывающий поток, пока пользователь не выберет
    "Выход". Если pystray/Pillow недоступны или это не Windows — просто
    запускает instance.run() как обычно, без трея.
    """
    try:
        import pystray
        from PIL import Image
    except ImportError:
        print("[tray] пакет pystray не установлен (pip install pystray) — "
              "работаем без трея, окно консоли останется видимым")
        instance.run()
        return

    if not w.IS_WINDOWS:
        print("[tray] трей доступен только на Windows — запускаемся в обычном "
              "режиме (для фона: nohup python kvm.py ... &)")
        instance.run()
        return

    log_path = _log_path()
    _detach_console(log_path)

    worker = threading.Thread(target=instance.run, daemon=True)
    worker.start()

    def show_log(icon, item):
        _open_log_window(log_path)

    def quit_app(icon, item):
        icon.stop()
        instance.shutdown()

    image = Image.open(_icon_image_path())
    menu = pystray.Menu(
        pystray.MenuItem("Показать консоль", show_log, default=True),
        pystray.MenuItem("Выход", quit_app),
    )
    icon = pystray.Icon("kvm-share", image, title, menu)
    icon.run()
