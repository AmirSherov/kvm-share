"""Тонкая обёртка над Win32: константы хуков, курсор, размеры экрана."""

import ctypes
import sys
from ctypes import wintypes

IS_WINDOWS = sys.platform == "win32"

# --- сообщения low-level хуков --------------------------------------------
WM_MOUSEMOVE = 0x0200
WM_MOUSEWHEEL = 0x020A
WM_MOUSEHWHEEL = 0x020E
LLMHF_INJECTED = 0x00000001

MOUSE_BUTTON_MSGS = {
    0x0201: ("left", True),     # WM_LBUTTONDOWN
    0x0202: ("left", False),    # WM_LBUTTONUP
    0x0204: ("right", True),    # WM_RBUTTONDOWN
    0x0205: ("right", False),   # WM_RBUTTONUP
    0x0207: ("middle", True),   # WM_MBUTTONDOWN
    0x0208: ("middle", False),  # WM_MBUTTONUP
}

KEY_DOWN_MSGS = (0x0100, 0x0104)  # WM_KEYDOWN, WM_SYSKEYDOWN
KEY_UP_MSGS = (0x0101, 0x0105)    # WM_KEYUP, WM_SYSKEYUP

# --- виртуальные коды клавиш ----------------------------------------------
VK_F9 = 0x78
VK_Q = 0x51
VK_S = 0x53
CTRL_VKS = {0x11, 0xA2, 0xA3}   # VK_CONTROL, VK_LCONTROL, VK_RCONTROL
ALT_VKS = {0x12, 0xA4, 0xA5}    # VK_MENU, VK_LMENU, VK_RMENU


class POINT(ctypes.Structure):
    _fields_ = [("x", wintypes.LONG), ("y", wintypes.LONG)]


if IS_WINDOWS:
    _user32 = ctypes.windll.user32
else:  # pragma: no cover - клиент может работать не только на Windows
    _user32 = None


def screen_size():
    """Размер основного монитора."""
    if IS_WINDOWS:
        return _user32.GetSystemMetrics(0), _user32.GetSystemMetrics(1)
    try:
        import tkinter as tk
        root = tk.Tk()
        root.withdraw()
        size = (root.winfo_screenwidth(), root.winfo_screenheight())
        root.destroy()
        return size
    except Exception:
        return 1920, 1080


def get_cursor_pos():
    point = POINT()
    _user32.GetCursorPos(ctypes.byref(point))
    return point.x, point.y


def set_cursor_pos(x, y):
    _user32.SetCursorPos(int(x), int(y))


def clipboard_sequence():
    """Счётчик изменений буфера обмена — дешёвый способ отследить правку.

    На других платформ счётчика нет — возвращаем None (опрос по содержимому).
    """
    return _user32.GetClipboardSequenceNumber() if IS_WINDOWS else None


def wheel_delta(mouse_data):
    """Извлечь величину прокрутки из mouseData (старшее слово, знаковое)."""
    return ctypes.c_short((mouse_data >> 16) & 0xFFFF).value / 120.0
