#!/usr/bin/env python
"""Точка входа Software KVM.

    python kvm.py                                  — спросит роль интерактивно
    python kvm.py server --side right              — главный ПК
    python kvm.py client --host 192.168.1.50       — управляемый ПК
"""

import sys
from pathlib import Path

# Чтобы скрипт работал и из исходников, и из собранного PyInstaller .exe.
sys.path.insert(0, str(Path(__file__).resolve().parent))


def _setup_console():
    """Русские сообщения должны читаться в cmd.exe, а не превращаться в кракозябры."""
    if sys.platform != "win32":
        return
    try:
        import ctypes
        ctypes.windll.kernel32.SetConsoleOutputCP(65001)
        ctypes.windll.kernel32.SetConsoleCP(65001)
    except Exception:
        pass
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass


if __name__ == "__main__":
    _setup_console()

    from kvmshare import main
    main()
