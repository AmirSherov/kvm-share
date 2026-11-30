"""Клиент: компьютер, которым управляют удалённо."""

import socket
import sys
import time

from pynput import keyboard, mouse

from . import winapi as w
from .clipboard import ClipboardSync
from .filetransfer import FileTransfer
from .protocol import Connection

RECONNECT_DELAY = 3.0


class Client:
    def __init__(self, host, port, sync_clipboard=True, download_dir=None):
        self.host = host
        self.port = port
        self.connection = None
        self.running = True

        self.mouse_ctl = mouse.Controller()
        self.kb_ctl = keyboard.Controller()
        self._held_vks = set()
        self._held_buttons = set()

        self.clipboard = (ClipboardSync(lambda: self.connection)
                          if sync_clipboard else None)
        self.files = FileTransfer(lambda: self.connection, download_dir)
        self._hotkeys = None

    # -- запуск ------------------------------------------------------------
    def run(self):
        width, height = w.screen_size()
        print(f"[client] экран {width}x{height}")
        print(f"[client] файлы приходят в {self.files.download_dir}")
        print("[client] Ctrl+Alt+S — отправить файлы из буфера обмена на сервер")

        if self.clipboard:
            self.clipboard.start()
        self._start_hotkeys()

        try:
            while self.running:
                self._session(width, height)
                if self.running:
                    time.sleep(RECONNECT_DELAY)
        except KeyboardInterrupt:
            pass
        finally:
            self._release_all()
            if self._hotkeys:
                self._hotkeys.stop()
            print("[client] остановлен")

    def shutdown(self):
        if not self.running:
            return
        self.running = False
        if self.connection:
            self.connection.close()

    def _start_hotkeys(self):
        try:
            self._hotkeys = keyboard.GlobalHotKeys(
                {"<ctrl>+<alt>+s": self.files.send_clipboard_files})
            self._hotkeys.start()
        except Exception as exc:
            print(f"[client] горячие клавиши недоступны: {exc}")

    def _session(self, width, height):
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.settimeout(5)
        try:
            sock.connect((self.host, self.port))
            sock.settimeout(None)
        except OSError as exc:
            print(f"[client] нет связи ({exc}), повтор через {RECONNECT_DELAY:.0f} с ...")
            sock.close()
            return

        self.connection = Connection(sock)
        print(f"[client] подключено к {self.host}:{self.port}")
        self.connection.send({"t": "hello", "w": width, "h": height,
                              "os": sys.platform})
        try:
            for header, payload in self.connection.messages():
                self._handle(header, payload)
        finally:
            print("[client] соединение закрыто")
            self._release_all()
            self.files.abort_all()
            self.connection.close()
            self.connection = None

    # -- обработка сообщений ------------------------------------------------
    def _handle(self, header, payload):
        kind = header.get("t")
        if kind == "hello":
            print(f"[client] сервер: {header.get('os', '?')}, "
                  f"экран {header.get('w', '?')}x{header.get('h', '?')}")
        elif kind == "pos":
            self.mouse_ctl.position = (header["x"], header["y"])
        elif kind == "click":
            self._apply_click(header["b"], header["p"])
        elif kind == "scroll":
            self.mouse_ctl.scroll(header.get("dx", 0), header.get("dy", 0))
        elif kind == "key":
            self._apply_key(header["vk"], header["p"])
        elif kind == "release_all":
            self._release_all()
        elif kind == "clip" and self.clipboard:
            self.clipboard.apply_remote(header, payload)
        elif kind and kind.startswith("file_"):
            self.files.handle(header, payload)

    def _apply_click(self, name, pressed):
        button = getattr(mouse.Button, name, None)
        if button is None:
            return
        try:
            if pressed:
                self.mouse_ctl.press(button)
                self._held_buttons.add(name)
            else:
                # Отпускаем только то, что действительно зажато: «пустой»
                # RBUTTONUP Windows воспринимает как правый клик.
                if name not in self._held_buttons:
                    return
                self.mouse_ctl.release(button)
                self._held_buttons.discard(name)
        except Exception as exc:
            print(f"[client] кнопка {name}: {exc}")

    def _apply_key(self, vk, pressed):
        key = keyboard.KeyCode.from_vk(vk)
        try:
            if pressed:
                self.kb_ctl.press(key)
                self._held_vks.add(vk)
            else:
                if vk not in self._held_vks:
                    return
                self.kb_ctl.release(key)
                self._held_vks.discard(vk)
        except Exception as exc:
            print(f"[client] клавиша vk={vk}: {exc}")

    def _release_all(self):
        """Снять всё, что осталось зажатым, — но только это."""
        for vk in list(self._held_vks):
            try:
                self.kb_ctl.release(keyboard.KeyCode.from_vk(vk))
            except Exception:
                pass
        self._held_vks.clear()

        for name in list(self._held_buttons):
            button = getattr(mouse.Button, name, None)
            if button is not None:
                try:
                    self.mouse_ctl.release(button)
                except Exception:
                    pass
        self._held_buttons.clear()
