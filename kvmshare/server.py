"""Сервер: компьютер, чьи мышь и клавиатура основные."""

import socket
import sys
import threading
import time

if sys.platform == "win32":
    from pynput import keyboard, mouse
    from . import winapi as w
else:
    from . import linuxapi as w
from .clipboard import ClipboardSync
from .filetransfer import FileTransfer
from .protocol import Connection

LOCAL, REMOTE = "local", "remote"

POLL_INTERVAL = 0.004   # 250 Гц — только детект края экрана и страховка
EDGE_MARGIN = 1
DRIFT_LIMIT = 100       # если курсор всё же уполз — вернуть его в центр


def clamp(value, low, high):
    return max(low, min(high, value))


def rescale(value, src_max, dst_max):
    """Пропорционально перенести координату между экранами разного размера."""
    if src_max <= 1:
        return 0
    return clamp(int(value / (src_max - 1) * (dst_max - 1)), 0, dst_max - 1)


class Server:
    def __init__(self, port, side, sensitivity=1.0, sync_clipboard=True,
                 download_dir=None):
        self.port = port
        self.side = side
        self.sensitivity = sensitivity

        self.width, self.height = w.screen_size()
        self.center = (self.width // 2, self.height // 2)
        self.remote_w, self.remote_h = self.width, self.height

        self.mode = LOCAL
        self.remote_x, self.remote_y = 0.0, 0.0
        self.connection = None
        self.listener = None
        self.running = True
        self._mode_lock = threading.RLock()

        self._pressed_vks = set()
        self._held_buttons = set()
        self._mouse_listener = None
        self._kb_listener = None
        self._suppress_warned = False
        self._backend = None        # Linux: evdev/uinput-бэкенд
        self._edge_armed = True     # защита от мгновенного повторного срабатывания края

        self.clipboard = (ClipboardSync(lambda: self.connection)
                          if sync_clipboard else None)
        self.files = FileTransfer(lambda: self.connection, download_dir)

    # -- запуск ------------------------------------------------------------
    def run(self):
        try:
            self._start_listeners()
        except Exception as exc:
            sys.exit(f"[server] не удалось запустить перехват ввода: {exc}\n"
                     f"[server] подробности о требованиях Linux — в README.")

        threading.Thread(target=self._poll_loop, daemon=True).start()
        if self.clipboard:
            self.clipboard.start()

        listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind(("0.0.0.0", self.port))
        listener.listen(1)
        # Таймаут, чтобы accept() просыпался и проверял self.running: на Linux
        # close() сокета из другого потока не прерывает блокирующий accept().
        listener.settimeout(0.5)
        self.listener = listener

        print(f"[server] экран {self.width}x{self.height}, второй ПК: {self.side}")
        print(f"[server] порт {self.port}, файлы приходят в {self.files.download_dir}")
        print("[server] F9 — переключить вручную | Ctrl+Alt+S — отправить файлы "
              "из буфера | Ctrl+Alt+Q — выход")
        print("[server] ждём клиента ...")

        try:
            while self.running:
                try:
                    sock, address = listener.accept()
                except socket.timeout:
                    continue
                except OSError:
                    break  # слушающий сокет закрыт извне (shutdown/трей)
                print(f"[server] клиент подключился: {address[0]}")
                self.connection = Connection(sock)
                self.connection.send({"t": "hello", "os": sys.platform,
                                      "w": self.width, "h": self.height})
                self._serve(self.connection)
                self._on_disconnect()
        except KeyboardInterrupt:
            pass
        finally:
            self.shutdown()

    def _serve(self, connection):
        for header, payload in connection.messages():
            kind = header.get("t")
            if kind == "hello":
                self.remote_w = int(header.get("w", self.width))
                self.remote_h = int(header.get("h", self.height))
                client_os = header.get("os", "?")
                print(f"[server] экран клиента: {self.remote_w}x{self.remote_h} ({client_os})")
            elif kind == "clip" and self.clipboard:
                self.clipboard.apply_remote(header, payload)
            elif kind and kind.startswith("file_"):
                self.files.handle(header, payload)

    def _on_disconnect(self):
        print("[server] клиент отключился")
        with self._mode_lock:
            if self.mode == REMOTE:
                self._switch_to_local()
        self.files.abort_all()
        if self.connection:
            self.connection.close()
        self.connection = None

    def shutdown(self):
        if not self.running:
            return
        self.running = False
        if self.clipboard:
            self.clipboard.stop()
        for listener in (self._mouse_listener, self._kb_listener):
            if listener:
                listener.stop()
        if self._backend:
            self._backend.stop()
        if self.connection:
            self.connection.close()
        if self.listener:
            try:
                self.listener.close()
            except OSError:
                pass
        print("[server] остановлен")

    # -- перехват ввода ----------------------------------------------------
    def _start_listeners(self):
        if w.IS_WINDOWS:
            self._mouse_listener = mouse.Listener(win32_event_filter=self._mouse_filter)
            self._kb_listener = keyboard.Listener(win32_event_filter=self._keyboard_filter)
            self._mouse_listener.start()
            self._kb_listener.start()
        else:
            from .linuxapi import LinuxInput
            self._backend = LinuxInput(self)
            self._backend.start()

    def refresh_screen(self):
        """Обновить геометрию экрана (Linux: мониторы могли переподключить)."""
        if not w.IS_WINDOWS:
            self.width, self.height = w.screen_size()
            self.center = (self.width // 2, self.height // 2)

    def _suppress(self, listener):
        """Заглушить текущее событие системно.

        Внутри pynput этот вызов возбуждает исключение, поэтому он всегда
        должен быть последним действием в фильтре.
        """
        try:
            listener.suppress_event()
        except AttributeError:
            if not self._suppress_warned:
                self._suppress_warned = True
                print("[server] ВНИМАНИЕ: suppress_event недоступен — "
                      "ввод будет дублироваться локально")

    def _mouse_filter(self, msg, data):
        if self.mode != REMOTE or self.connection is None:
            return
        if data.flags & w.LLMHF_INJECTED:
            return

        if msg == w.WM_MOUSEMOVE:
            # Хук вызывается ДО того, как система сдвинет курсор, поэтому
            # текущая позиция курсора — это точка отсчёта, а data.pt — куда
            # он собирался поехать. Разница и есть чистая дельта движения.
            anchor_x, anchor_y = w.get_cursor_pos()
            self._move_remote(data.pt.x - anchor_x, data.pt.y - anchor_y)
        elif msg in w.MOUSE_BUTTON_MSGS:
            name, pressed = w.MOUSE_BUTTON_MSGS[msg]
            if pressed:
                self._held_buttons.add(name)
            else:
                self._held_buttons.discard(name)
            self.connection.send({"t": "click", "b": name, "p": pressed})
        elif msg in (w.WM_MOUSEWHEEL, w.WM_MOUSEHWHEEL):
            delta = w.wheel_delta(data.mouseData)
            if msg == w.WM_MOUSEWHEEL:
                self.connection.send({"t": "scroll", "dx": 0, "dy": delta})
            else:
                self.connection.send({"t": "scroll", "dx": delta, "dy": 0})
        else:
            return

        # Курсор физически замирает — на этом экране он больше не дёргается.
        self._suppress(self._mouse_listener)

    def _keyboard_filter(self, msg, data):
        vk = data.vkCode
        down = msg in w.KEY_DOWN_MSGS
        if not (down or msg in w.KEY_UP_MSGS):
            return

        if down:
            self._pressed_vks.add(vk)
        else:
            self._pressed_vks.discard(vk)

        ctrl_alt = bool(self._pressed_vks & w.CTRL_VKS) and bool(self._pressed_vks & w.ALT_VKS)

        if vk == w.VK_Q and ctrl_alt:
            if down:
                print("[server] выход по Ctrl+Alt+Q")
                threading.Thread(target=self.shutdown, daemon=True).start()
            self._suppress(self._kb_listener)
            return

        if vk == w.VK_S and ctrl_alt:
            if down:
                self.files.send_clipboard_files()
            self._suppress(self._kb_listener)
            return

        if vk == w.VK_F9:
            if down:
                self.toggle_mode()
            self._suppress(self._kb_listener)
            return

        if self.mode != REMOTE or self.connection is None:
            return

        self.connection.send({"t": "key", "vk": vk, "p": down})
        self._suppress(self._kb_listener)

    # -- движение по удалённому экрану -------------------------------------
    def _move_remote(self, dx, dy):
        if dx == 0 and dy == 0:
            return
        self.remote_x = clamp(self.remote_x + dx * self.sensitivity, 0, self.remote_w - 1)
        self.remote_y = clamp(self.remote_y + dy * self.sensitivity, 0, self.remote_h - 1)
        self.connection.send({"t": "pos", "x": int(self.remote_x),
                              "y": int(self.remote_y)})
        if self._at_return_edge(self.remote_x, self.remote_y):
            with self._mode_lock:
                self._switch_to_local()

    # -- фоновый опрос -----------------------------------------------------
    def _poll_loop(self):
        while self.running:
            try:
                if self.mode == LOCAL:
                    self._tick_local()
                else:
                    self._tick_remote()
            except Exception as exc:
                print(f"[server] ошибка в цикле опроса: {exc}")
            time.sleep(POLL_INTERVAL)

    def _tick_local(self):
        if self.connection is None or not self.connection.alive:
            return
        x, y = w.get_cursor_pos()
        if not self._edge_armed:
            # После возврата с удалённого ПК курсор оказывается у самого края.
            # Ждём, пока он отойдёт от края (варп курсора в Wayland асинхронный),
            # иначе переключение сработало бы повторно прямо в момент возврата.
            if not self._at_trigger_edge(x, y):
                self._edge_armed = True
            return
        if self._at_trigger_edge(x, y):
            with self._mode_lock:
                if self.mode == LOCAL:
                    self._switch_to_remote(x, y)

    def _tick_remote(self):
        if self.connection is None or not self.connection.alive:
            with self._mode_lock:
                self._switch_to_local()
            return
        # Страховка (Windows): если подавление движения по какой-то причине
        # не работает, не даём курсору уехать в край экрана и потерять дельты.
        # На Linux курсор заморожен захватом evdev — дрифтовать не может.
        if w.IS_WINDOWS:
            x, y = w.get_cursor_pos()
            if abs(x - self.center[0]) > DRIFT_LIMIT or abs(y - self.center[1]) > DRIFT_LIMIT:
                w.set_cursor_pos(*self.center)

    # -- границы экранов ---------------------------------------------------
    def _at_trigger_edge(self, x, y):
        if self.side == "right":
            return x >= self.width - 1 - EDGE_MARGIN
        if self.side == "left":
            return x <= EDGE_MARGIN
        if self.side == "bottom":
            return y >= self.height - 1 - EDGE_MARGIN
        return y <= EDGE_MARGIN

    def _at_return_edge(self, x, y):
        if self.side == "right":
            return x <= 0
        if self.side == "left":
            return x >= self.remote_w - 1
        if self.side == "bottom":
            return y <= 0
        return y >= self.remote_h - 1

    # -- переключение ------------------------------------------------------
    def _switch_to_remote(self, x, y):
        if self.side in ("left", "right"):
            self.remote_x = 0 if self.side == "right" else self.remote_w - 1
            self.remote_y = rescale(y, self.height, self.remote_h)
        else:
            self.remote_x = rescale(x, self.width, self.remote_w)
            self.remote_y = 0 if self.side == "bottom" else self.remote_h - 1

        self.mode = REMOTE
        w.set_cursor_pos(*self.center)
        if self.connection:
            self.connection.send({"t": "pos", "x": int(self.remote_x),
                                  "y": int(self.remote_y)})
        print("[server] --> УДАЛЁННЫЙ ПК")

    def _switch_to_local(self):
        if self.mode == LOCAL:
            return
        self.mode = LOCAL
        self._edge_armed = False

        if self.connection:
            # Отпускаем только реально зажатые кнопки: лишний «отпуск» ПКМ
            # Windows трактует как правый клик и открывает контекстное меню.
            for name in list(self._held_buttons):
                self.connection.send({"t": "click", "b": name, "p": False})
            self.connection.send({"t": "release_all"})
        self._held_buttons.clear()

        if self.side in ("left", "right"):
            x = self.width - 3 if self.side == "right" else 2
            y = rescale(self.remote_y, self.remote_h, self.height)
        else:
            x = rescale(self.remote_x, self.remote_w, self.width)
            y = self.height - 3 if self.side == "bottom" else 2
        w.set_cursor_pos(x, y)
        print("[server] <-- ЭТОТ ПК")

    def toggle_mode(self):
        with self._mode_lock:
            if self.connection is None or not self.connection.alive:
                print("[server] клиент не подключён")
                return
            if self.mode == LOCAL:
                self._switch_to_remote(*w.get_cursor_pos())
            else:
                self._switch_to_local()
