"""Linux-бэкенд сервера: перехват ввода через evdev, курсор через Hyprland.

Работает на Wayland (проверено на Hyprland) и не зависит от композитора в
части ввода:

- Физические мышь и клавиатура открываются через evdev и захватываются
  эксклюзивно (EVIOCGRAB) — композитор перестаёт получать их события.
- В LOCAL-режиме события пробрасываются в виртуальные устройства uinput
  («KVM Share Virtual Mouse/Keyboard»), и композитор обрабатывает их как
  обычный ввод. В REMOTE-режиме события переводятся в протокол программы
  (Windows VK-коды) и уходят клиенту — локальный курсор при этом замирает.
- Горячие клавиши (F9, Ctrl+Alt+S, Ctrl+Alt+Q) распознаются из сырых
  evdev-событий и подавляются в обоих режимах — как low-level хук Windows.

Позиция курсора, размер экрана и «варп» курсора идут через UNIX-сокет
Hyprland (запрос ~0.01 мс, можно опрашивать на 250 Гц). Для другого
композитора нужен свой аналог этих трёх функций.

Права: чтение /dev/input/event* и запись /dev/uinput. Обычно их даёт
logind/udev-ACL активному пользователю; если нет — см. README (udev-правило).
При завершении процесса ядро само снимает захват и удаляет виртуальные
устройства, так что ввод возвращается системе даже при аварийном выходе.
"""

import json
import os
import selectors
import socket
import sys
import threading
import time

import evdev
from evdev import InputDevice, UInput, ecodes as e

IS_WINDOWS = False
IS_LINUX = True

RESCAN_INTERVAL = 2.0     # поиск новых/отвалившихся устройств
SELECT_TIMEOUT = 0.25
VIRTUAL_NAME_PREFIX = "KVM Share Virtual"

# --- сокет Hyprland --------------------------------------------------------

_origin = (0, 0)          # смещение раскладки мониторов (могут быть отрицательные x/y)
_size = (1920, 1080)
_legacy_move = False      # старый синтаксис dispatch movecursor (Hyprland < 0.5x)


def _hypr_socket_path():
    sig = os.environ.get("HYPRLAND_INSTANCE_SIGNATURE")
    if not sig:
        return None
    runtime = os.environ.get("XDG_RUNTIME_DIR") or f"/run/user/{os.getuid()}"
    return f"{runtime}/hypr/{sig}/.socket.sock"


def _hypr_request(command):
    """Один запрос к сокету Hyprland (соединение на каждый запрос)."""
    path = _hypr_socket_path()
    if path is None:
        raise RuntimeError("Hyprland не обнаружен (нет HYPRLAND_INSTANCE_SIGNATURE)")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(2.0)
        sock.connect(path)
        sock.sendall(command.encode("utf-8"))
        chunks = []
        while True:
            chunk = sock.recv(65536)
            if not chunk:
                break
            chunks.append(chunk)
    return b"".join(chunks).decode("utf-8", "replace")


def _monitors_bbox():
    """Объединённая рамка всех мониторов в логических координатах."""
    monitors = json.loads(_hypr_request("j/monitors"))
    min_x = min_y = None
    max_right = max_bottom = 0
    for m in monitors:
        if m.get("disabled"):
            continue
        scale = m.get("scale") or 1.0
        w = m["width"] / scale
        h = m["height"] / scale
        if m.get("transform", 0) in (1, 3, 5, 7):   # повёрнут на 90/270
            w, h = h, w
        x, y = m.get("x", 0), m.get("y", 0)
        min_x = x if min_x is None else min(min_x, x)
        min_y = y if min_y is None else min(min_y, y)
        max_right = max(max_right, x + w)
        max_bottom = max(max_bottom, y + h)
    if min_x is None:
        return None
    return min_x, min_y, max_right - min_x, max_bottom - min_y


def screen_size():
    """Размер рабочей области (все мониторы), обновляет кэш геометрии."""
    global _origin, _size
    try:
        bbox = _monitors_bbox()
        if bbox:
            _origin = (int(bbox[0]), int(bbox[1]))
            _size = (max(1, round(bbox[2])), max(1, round(bbox[3])))
    except Exception:
        pass  # при временной ошибке оставляем прошлую геометрию
    return _size


def get_cursor_pos():
    raw = _hypr_request("cursorpos")
    x, y = raw.split(",")
    return int(x.strip()) - _origin[0], int(y.strip()) - _origin[1]


def set_cursor_pos(x, y):
    global _legacy_move
    x = int(x) + _origin[0]
    y = int(y) + _origin[1]
    if not _legacy_move:
        answer = _hypr_request(f"dispatch hl.dsp.cursor.move({{x={x}, y={y}}})")
        if not answer.startswith("error"):
            return
        _legacy_move = True   # Hyprland со старым синтаксисом dispatch
    _hypr_request(f"dispatch movecursor {x} {y}")


def check_available():
    """Проверить на старте, что сокет Hyprland отвечает."""
    screen_size()
    get_cursor_pos()


# --- трансляция evdev -> Windows VK ----------------------------------------
# Проводной протокол не меняется: клиент (Windows) получает те же VK-коды,
# что присылал бы Windows-сервер, поэтому старый клиент совместим.

EVDEV_TO_VK = {}

for _i, _ch in enumerate("QWERTYUIOP"):          # KEY_Q..KEY_P
    EVDEV_TO_VK[16 + _i] = ord(_ch)
for _i, _ch in enumerate("ASDFGHJKL"):           # KEY_A..KEY_L
    EVDEV_TO_VK[30 + _i] = ord(_ch)
for _i, _ch in enumerate("ZXCVBNM"):             # KEY_Z..KEY_M
    EVDEV_TO_VK[44 + _i] = ord(_ch)
for _i, _ch in enumerate("123456789"):           # KEY_1..KEY_9
    EVDEV_TO_VK[2 + _i] = ord(_ch)
EVDEV_TO_VK[11] = ord("0")                       # KEY_0
for _i in range(10):                             # KEY_F1..KEY_F10
    EVDEV_TO_VK[59 + _i] = 0x70 + _i
EVDEV_TO_VK[87] = 0x7A                           # KEY_F11
EVDEV_TO_VK[88] = 0x7B                           # KEY_F12
for _i in range(12):                             # KEY_F13..KEY_F24
    EVDEV_TO_VK[183 + _i] = 0x7C + _i
for _i, _code in enumerate((71, 72, 73, 75, 76, 77, 79, 80, 81, 82)):
    EVDEV_TO_VK[_code] = 0x60 + _i               # KP0..KP9 -> VK_NUMPAD0..9

EVDEV_TO_VK.update({
    e.KEY_ESC: 0x1B,            # VK_ESCAPE
    e.KEY_MINUS: 0xBD,          # VK_OEM_MINUS
    e.KEY_EQUAL: 0xBB,          # VK_OEM_PLUS
    e.KEY_BACKSPACE: 0x08,      # VK_BACK
    e.KEY_TAB: 0x09,
    e.KEY_LEFTBRACE: 0xDB,      # VK_OEM_4
    e.KEY_RIGHTBRACE: 0xDD,     # VK_OEM_6
    e.KEY_ENTER: 0x0D,
    e.KEY_LEFTCTRL: 0xA2,       # VK_LCONTROL
    e.KEY_SEMICOLON: 0xBA,      # VK_OEM_1
    e.KEY_APOSTROPHE: 0xDE,     # VK_OEM_7
    e.KEY_GRAVE: 0xC0,          # VK_OEM_3
    e.KEY_LEFTSHIFT: 0xA0,      # VK_LSHIFT
    e.KEY_BACKSLASH: 0xDC,      # VK_OEM_5
    e.KEY_COMMA: 0xBC,          # VK_OEM_COMMA
    e.KEY_DOT: 0xBE,            # VK_OEM_PERIOD
    e.KEY_SLASH: 0xBF,          # VK_OEM_2
    e.KEY_RIGHTSHIFT: 0xA1,     # VK_RSHIFT
    e.KEY_KPASTERISK: 0x6A,     # VK_MULTIPLY
    e.KEY_LEFTALT: 0xA4,        # VK_LMENU
    e.KEY_SPACE: 0x20,
    e.KEY_CAPSLOCK: 0x14,       # VK_CAPITAL
    e.KEY_NUMLOCK: 0x90,
    e.KEY_SCROLLLOCK: 0x91,     # VK_SCROLL
    e.KEY_KPMINUS: 0x6D,        # VK_SUBTRACT
    e.KEY_KPPLUS: 0x6B,         # VK_ADD
    e.KEY_KPDOT: 0x6E,          # VK_DECIMAL
    e.KEY_102ND: 0xE2,          # VK_OEM_102 (< > на европейских раскладках)
    e.KEY_KPENTER: 0x0D,
    e.KEY_RIGHTCTRL: 0xA3,      # VK_RCONTROL
    e.KEY_KPSLASH: 0x6F,        # VK_DIVIDE
    e.KEY_SYSRQ: 0x2C,          # VK_SNAPSHOT
    e.KEY_RIGHTALT: 0xA5,       # VK_RMENU
    e.KEY_HOME: 0x24,
    e.KEY_UP: 0x26,
    e.KEY_PAGEUP: 0x21,         # VK_PRIOR
    e.KEY_LEFT: 0x25,
    e.KEY_RIGHT: 0x27,
    e.KEY_END: 0x23,
    e.KEY_DOWN: 0x28,
    e.KEY_PAGEDOWN: 0x22,       # VK_NEXT
    e.KEY_INSERT: 0x2D,
    e.KEY_DELETE: 0x2E,
    e.KEY_MUTE: 0xAD,           # VK_VOLUME_MUTE
    e.KEY_VOLUMEDOWN: 0xAE,
    e.KEY_VOLUMEUP: 0xAF,
    e.KEY_KPEQUAL: 0xBB,
    e.KEY_PAUSE: 0x13,
    e.KEY_KPCOMMA: 0xBC,
    e.KEY_HANGEUL: 0x15,        # VK_HANGUL
    e.KEY_HANJA: 0x19,          # VK_HANJA
    e.KEY_LEFTMETA: 0x5B,       # VK_LWIN
    e.KEY_RIGHTMETA: 0x5C,      # VK_RWIN
    e.KEY_COMPOSE: 0x5D,        # VK_APPS
    e.KEY_STOP: 0xA9,           # VK_BROWSER_STOP
    e.KEY_HELP: 0x2F,
    e.KEY_CALC: 0xB7,           # VK_LAUNCH_APP2
    e.KEY_SLEEP: 0x5F,          # VK_SLEEP
    e.KEY_PROG1: 0xB6,          # VK_LAUNCH_APP1
    e.KEY_WWW: 0xAC,            # VK_BROWSER_HOME
    e.KEY_MAIL: 0xB4,           # VK_LAUNCH_MAIL
    e.KEY_BOOKMARKS: 0xAB,      # VK_BROWSER_FAVORITES
    e.KEY_BACK: 0xA6,           # VK_BROWSER_BACK
    e.KEY_FORWARD: 0xA7,        # VK_BROWSER_FORWARD
    e.KEY_NEXTSONG: 0xB0,       # VK_MEDIA_NEXT_TRACK
    e.KEY_PLAYPAUSE: 0xB3,      # VK_MEDIA_PLAY_PAUSE
    e.KEY_PREVIOUSSONG: 0xB1,   # VK_MEDIA_PREV_TRACK
    e.KEY_STOPCD: 0xB2,         # VK_MEDIA_STOP
    e.KEY_HOMEPAGE: 0xAC,
    e.KEY_REFRESH: 0xA8,        # VK_BROWSER_REFRESH
    e.KEY_SEARCH: 0xAA,         # VK_BROWSER_SEARCH
    e.KEY_CANCEL: 0x03,
    e.KEY_MEDIA: 0xB5,          # VK_LAUNCH_MEDIA_SELECT
})

MOUSE_BUTTONS = {
    e.BTN_LEFT: "left",
    e.BTN_RIGHT: "right",
    e.BTN_MIDDLE: "middle",
    e.BTN_SIDE: "x1",
    e.BTN_EXTRA: "x2",
}

# Горячие клавиши в сырых evdev-кодах
KEY_F9, KEY_Q, KEY_S = e.KEY_F9, e.KEY_Q, e.KEY_S
CTRL_KEYS = {e.KEY_LEFTCTRL, e.KEY_RIGHTCTRL}
ALT_KEYS = {e.KEY_LEFTALT, e.KEY_RIGHTALT}


def _classify(dev):
    """mouse / keyboard / media / None — по возможностям устройства."""
    caps = dev.capabilities()
    keys = set(caps.get(e.EV_KEY, []))
    rel = set(caps.get(e.EV_REL, []))
    if e.REL_X in rel and e.REL_Y in rel:
        return "mouse"
    if e.KEY_A in keys and e.KEY_ENTER in keys:
        return "keyboard"
    if keys & {e.KEY_VOLUMEUP, e.KEY_MUTE, e.KEY_PLAYPAUSE, e.KEY_NEXTSONG}:
        return "media"
    return None


class LinuxInput:
    """Захват физических устройств, проброс в uinput или в сеть.

    Вызывает методы сервера так же, как это делали бы Windows-хуки:
    _move_remote(dx, dy), connection.send(...), toggle_mode(),
    files.send_clipboard_files(), shutdown().
    """

    def __init__(self, server, log=print):
        self.server = server
        self._log = log
        self._devices = {}        # path -> [InputDevice, kind, has_hi_res]
        self._selector = selectors.DefaultSelector()
        self._ui_mouse = None
        self._ui_keyboard = None
        self._thread = None
        self._running = False
        self._pressed = set()     # зажатые evdev-коды (для горячих клавиш)
        self._wheel_acc = {}      # path -> [накопленный dx, dy] для hi-res колёс
        self._move_acc = [0, 0]   # дельты мыши до SYN_REPORT (REMOTE-режим)
        self._grab_warned = set()

    # -- запуск / останов ---------------------------------------------------
    def start(self):
        check_available()
        self._ui_mouse = UInput(
            {e.EV_REL: [e.REL_X, e.REL_Y, e.REL_WHEEL, e.REL_HWHEEL,
                        e.REL_WHEEL_HI_RES, e.REL_HWHEEL_HI_RES],
             e.EV_KEY: [e.BTN_LEFT, e.BTN_RIGHT, e.BTN_MIDDLE,
                        e.BTN_SIDE, e.BTN_EXTRA]},
            name=f"{VIRTUAL_NAME_PREFIX} Mouse")
        self._ui_keyboard = UInput(
            {e.EV_KEY: list(range(1, 249)),
             e.EV_MSC: [e.MSC_SCAN]},
            name=f"{VIRTUAL_NAME_PREFIX} Keyboard")
        self._running = True
        self._rescan()
        if not self._devices:
            self._cleanup()
            raise RuntimeError("не найдено ни одной мыши/клавиатуры в /dev/input")
        self._thread = threading.Thread(target=self._read_loop, daemon=True)
        self._thread.start()

    def stop(self):
        self._running = False
        if self._thread:
            self._thread.join(timeout=2.0)
            self._thread = None

    def _cleanup(self):
        for path in list(self._devices):
            self._close_device(path)
        try:
            self._selector.close()
        except Exception:
            pass
        for ui in (self._ui_mouse, self._ui_keyboard):
            if ui is not None:
                try:
                    ui.close()
                except Exception:
                    pass
        self._ui_mouse = self._ui_keyboard = None

    # -- устройства ----------------------------------------------------------
    def _rescan(self):
        paths = set(evdev.list_devices())
        for path in list(self._devices):
            if path not in paths:
                self._close_device(path)
        for path in sorted(paths):
            if path in self._devices:
                continue
            try:
                dev = InputDevice(path)
            except OSError:
                continue
            if dev.name.startswith(VIRTUAL_NAME_PREFIX):
                dev.close()      # собственные виртуальные устройства не трогаем
                continue
            kind = _classify(dev)
            if kind is None:
                dev.close()
                continue
            try:
                dev.grab()
            except OSError as exc:
                if path not in self._grab_warned:
                    self._grab_warned.add(path)
                    self._log(f"[server] не удалось захватить {dev.name}: {exc}")
                dev.close()
                continue
            caps = dev.capabilities()
            has_hi_res = e.REL_WHEEL_HI_RES in set(caps.get(e.EV_REL, []))
            self._devices[path] = [dev, kind, has_hi_res]
            self._wheel_acc[path] = [0.0, 0.0]
            self._selector.register(dev.fd, selectors.EVENT_READ, path)
            self._log(f"[server] перехвачено: {dev.name} ({kind})")

    def _close_device(self, path):
        entry = self._devices.pop(path, None)
        self._wheel_acc.pop(path, None)
        if entry is None:
            return
        dev = entry[0]
        try:
            self._selector.unregister(dev.fd)
        except (KeyError, ValueError, OSError):
            pass
        try:
            dev.ungrab()
        except OSError:
            pass
        try:
            dev.close()
        except OSError:
            pass

    # -- чтение событий -------------------------------------------------------
    def _read_loop(self):
        last_rescan = time.monotonic()
        try:
            while self._running:
                now = time.monotonic()
                if now - last_rescan >= RESCAN_INTERVAL:
                    self._rescan()
                    self.server.refresh_screen()
                    last_rescan = now
                for key, _ in self._selector.select(timeout=SELECT_TIMEOUT):
                    path = key.data
                    entry = self._devices.get(path)
                    if entry is None:
                        continue
                    dev = entry[0]
                    try:
                        events = list(dev.read())
                    except BlockingIOError:
                        continue
                    except OSError:
                        self._close_device(path)   # устройство отключили
                        continue
                    for ev in events:
                        self._handle_event(path, entry, ev)
        except Exception as exc:
            self._log(f"[server] ошибка цикла ввода: {exc}")
        finally:
            self._cleanup()

    def _handle_event(self, path, entry, ev):
        dev, kind, has_hi_res = entry
        server = self.server
        remote = (server.mode == "remote" and server.connection is not None
                  and server.connection.alive)

        if ev.type == e.EV_SYN:
            if ev.code == e.SYN_REPORT:
                if remote and kind == "mouse":
                    dx, dy = self._move_acc
                    self._move_acc = [0, 0]
                    if dx or dy:
                        server._move_remote(dx, dy)
                elif not remote:
                    ui = self._ui_mouse if kind == "mouse" else self._ui_keyboard
                    ui.syn()
            return

        if kind == "mouse":
            self._handle_mouse(path, ev, remote, has_hi_res)
        else:
            self._handle_key(path, ev, remote, kind)

    def _handle_mouse(self, path, ev, remote, has_hi_res):
        server = self.server
        if ev.type == e.EV_REL:
            if not remote:
                self._ui_mouse.write(ev.type, ev.code, ev.value)
                return
            if ev.code == e.REL_X:
                self._move_acc[0] += ev.value
            elif ev.code == e.REL_Y:
                self._move_acc[1] += ev.value
            elif ev.code in (e.REL_WHEEL, e.REL_HWHEEL) and not has_hi_res:
                if ev.code == e.REL_WHEEL:
                    server.connection.send({"t": "scroll", "dx": 0, "dy": ev.value})
                else:
                    server.connection.send({"t": "scroll", "dx": ev.value, "dy": 0})
            elif ev.code in (e.REL_WHEEL_HI_RES, e.REL_HWHEEL_HI_RES):
                # Высокоточное колесо: 120 единиц = один «щелчок» (WHEEL_DELTA).
                acc = self._wheel_acc[path]
                idx = 0 if ev.code == e.REL_WHEEL_HI_RES else 1
                acc[idx] += ev.value / 120.0
                whole = int(acc[idx])
                if whole:
                    acc[idx] -= whole
                    if idx == 0:
                        server.connection.send({"t": "scroll", "dx": 0, "dy": whole})
                    else:
                        server.connection.send({"t": "scroll", "dx": whole, "dy": 0})
        elif ev.type == e.EV_KEY:
            name = MOUSE_BUTTONS.get(ev.code)
            if name is None:
                return
            if not remote:
                self._ui_mouse.write(ev.type, ev.code, ev.value)
                return
            if ev.value:
                server._held_buttons.add(name)
            else:
                server._held_buttons.discard(name)
            server.connection.send({"t": "click", "b": name, "p": bool(ev.value)})

    def _handle_key(self, path, ev, remote, kind):
        server = self.server
        if ev.type == e.EV_MSC:
            if not remote and kind == "keyboard":
                self._ui_keyboard.write(ev.type, ev.code, ev.value)
            return
        if ev.type != e.EV_KEY:
            return

        code, value = ev.code, ev.value
        if value == 2:      # автоповтор: локально его генерирует сам композитор
            if remote:
                vk = EVDEV_TO_VK.get(code)
                if vk is not None:
                    server.connection.send({"t": "key", "vk": vk, "p": True})
            return
        if value:
            self._pressed.add(code)
        else:
            self._pressed.discard(code)

        ctrl_alt = bool(self._pressed & CTRL_KEYS) and bool(self._pressed & ALT_KEYS)

        if code == KEY_Q and ctrl_alt:
            if value:
                self._log("[server] выход по Ctrl+Alt+Q")
                threading.Thread(target=server.shutdown, daemon=True).start()
            return
        if code == KEY_S and ctrl_alt:
            if value:
                server.files.send_clipboard_files()
            return
        if code == KEY_F9:
            if value:
                server.toggle_mode()
            return

        if not remote:
            self._ui_keyboard.write(ev.type, code, value)
            return
        vk = EVDEV_TO_VK.get(code)
        if vk is not None:
            server.connection.send({"t": "key", "vk": vk, "p": bool(value)})