#!/usr/bin/env python
"""Интеграционный тест Linux-сервера (Hyprland/Wayland).

Создаёт виртуальные тестовые мышь/клавиатуру (uinput), запускает сервер,
подключается к нему как клиент и проверяет весь цикл:
  1. Проброс ввода локально (LOCAL) — события доходят до виртуальных устройств.
  2. Переключение по краю экрана и заморозка локального курсора (REMOTE).
  3. Отправку движений/кликов/клавиш/скролла клиенту в Windows-формате.
  4. Возврат по противоположному краю и повторное срабатывание (rearm).
  5. Горячие клавиши F9 и Ctrl+Alt+Q.
  6. Буфер обмена (текст, картинка) в обе стороны + защита от эха.
  7. Передачу файлов по Ctrl+Alt+S в обе стороны.

ВНИМАНИЕ: тест двигает настоящий курсор и на ~20 секунд перехватывает
настоящий ввод (пробрасывая его обратно). Желательно не трогать мышь и
клавиатуру во время теста — хотя тест умеет переживать случайные движения
и повторяет помехо-зависимые проверки. Аварийный выход — Ctrl+Alt+Q.

Запуск:  .venv/bin/python tests/linux_integration.py
"""

import os
import select
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

import evdev                                    # noqa: E402
from evdev import UInput, ecodes as e            # noqa: E402
from kvmshare import linuxapi as la             # noqa: E402
from kvmshare.protocol import Connection        # noqa: E402

PORT = 5599
MESSAGES = []
LOCK = threading.Lock()
PASSED = []


def ok(name):
    PASSED.append(name)
    print(f"  ok: {name}")


def wait_for(pred, timeout=5.0, desc="", start=0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        with LOCK:
            for h, p in MESSAGES[start:]:
                if pred(h, p):
                    return h, p
        time.sleep(0.02)
    raise AssertionError(f"не дождались: {desc}")


def wait_cursor(pred, timeout=3.0, desc=""):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            if pred(la.get_cursor_pos()):
                return
        except Exception:
            pass
        time.sleep(0.05)
    raise AssertionError(f"курсор не пришёл в нужное место: {desc}")


def emit(ui, type_, code, value):
    ui.write(type_, code, value)
    ui.syn()


def tap(ui, code):
    emit(ui, e.EV_KEY, code, 1)
    time.sleep(0.02)
    emit(ui, e.EV_KEY, code, 0)


def find_virtual(name):
    for path in evdev.list_devices():
        try:
            dev = evdev.InputDevice(path)
        except OSError:
            continue
        if dev.name == name:
            return dev
        dev.close()
    return None


def read_events(dev, timeout=0.6):
    """Прочитать всё, что появилось на устройстве за timeout (без захвата)."""
    out = []
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        r, _, _ = select.select([dev.fd], [], [], 0.05)
        if r:
            try:
                out.extend(dev.read())
            except (BlockingIOError, OSError):
                pass
    return out


def has_event(events, type_, code, value):
    return any(ev.type == type_ and ev.code == code and ev.value == value
               for ev in events)


class Rig:
    """Тестовые устройства + проверка/приведение режима сервера."""

    def __init__(self, mouse, kbd, vm, vk, width, height):
        self.mouse, self.kbd, self.vm, self.vk = mouse, kbd, vm, vk
        self.width, self.height = width, height

    def is_local(self):
        """Пробный ход: в LOCAL он доходит до виртуальной мыши, в REMOTE — нет.
        Движение вертикальное и netrо — не задевает края переключения
        (тест использует side=right) и не сдвигает курсор пользователя."""
        emit(self.mouse, e.EV_REL, e.REL_Y, 5)
        emit(self.mouse, e.EV_REL, e.REL_Y, -5)
        evs = read_events(self.vm, 0.3)
        return (has_event(evs, e.EV_REL, e.REL_Y, 5)
                and has_event(evs, e.EV_REL, e.REL_Y, -5))

    def ensure_local(self):
        if not self.is_local():
            tap(self.kbd, e.KEY_F9)
            time.sleep(0.3)

    def ensure_remote(self):
        if self.is_local():
            tap(self.kbd, e.KEY_F9)
            time.sleep(0.3)
        # отойти от края возврата (x=0), чтобы случайное движение мыши
        # пользователя не вернуло режим обратно
        emit(self.mouse, e.EV_REL, e.REL_X, 50)
        time.sleep(0.1)

    def trigger_edge(self):
        """Подвести курсор к правому краю и дождаться перехода в REMOTE."""
        n = len(MESSAGES)
        for _ in range(10):
            la.set_cursor_pos(self.width - 1, 600)
            try:
                return wait_for(lambda h, p: h.get("t") == "pos" and h.get("x") == 0,
                                timeout=0.5, desc="pos x=0", start=n)
            except AssertionError:
                continue
        raise AssertionError("край экрана не сработал за 10 попыток")


def main():
    la.screen_size()
    width, height = la._size
    print(f"экран: {width}x{height}")
    print("Тест перехватит ввод на ~20 секунд. Не трогайте мышь/клавиатуру.")
    print("Аварийный выход: Ctrl+Alt+Q. Старт через 3 секунды ...")
    time.sleep(3)

    test_mouse = UInput(
        {e.EV_REL: [e.REL_X, e.REL_Y, e.REL_WHEEL, e.REL_HWHEEL],
         e.EV_KEY: [e.BTN_LEFT, e.BTN_RIGHT, e.BTN_MIDDLE]},
        name="KVM Test Mouse")
    test_kbd = UInput({e.EV_KEY: list(range(1, 249))}, name="KVM Test Keyboard")

    tmp = Path(tempfile.mkdtemp(prefix="kvm-test-"))
    dl_dir = tmp / "downloads"
    server_log = open(tmp / "server.log", "w+")
    server = None
    conn = None
    vm = vk = None

    def hard_deadline(signum, frame):
        raise TimeoutError("общий дедлайн теста")

    signal.signal(signal.SIGALRM, hard_deadline)
    signal.alarm(120)

    try:
        server = subprocess.Popen(
            [sys.executable, str(ROOT / "kvm.py"), "server",
             "--side", "right", "--port", str(PORT),
             "--download-dir", str(dl_dir)],
            stdout=server_log, stderr=subprocess.STDOUT,
            env={**os.environ, "PYTHONUNBUFFERED": "1"})
        time.sleep(1.5)
        assert server.poll() is None, "сервер не стартовал, см. лог"

        vm = find_virtual("KVM Share Virtual Mouse")
        vk = find_virtual("KVM Share Virtual Keyboard")
        assert vm and vk, "сервер не создал виртуальные устройства"
        rig = Rig(test_mouse, test_kbd, vm, vk, width, height)

        sock = socket.create_connection(("127.0.0.1", PORT), timeout=5)
        conn = Connection(sock)
        conn.send({"t": "hello", "w": 1920, "h": 1080, "os": "win32"})

        def reader():
            for h, p in conn.messages():
                with LOCK:
                    MESSAGES.append((h, p))

        threading.Thread(target=reader, daemon=True).start()
        wait_for(lambda h, p: h.get("t") == "hello" and h.get("os") == "linux",
                 desc="hello от сервера")
        ok("рукопожатие (сервер linux, клиент win32)")

        # 1. LOCAL: проброс движения мыши и клавиш на виртуальные устройства
        rig.ensure_local()
        emit(test_mouse, e.EV_REL, e.REL_X, 30)
        assert has_event(read_events(vm), e.EV_REL, e.REL_X, 30), \
            "движение мыши не проброшено в виртуальную мышь"
        emit(test_kbd, e.EV_KEY, e.KEY_A, 1)
        assert has_event(read_events(vk), e.EV_KEY, e.KEY_A, 1), \
            "нажатие клавиши не проброшено в виртуальную клавиатуру"
        emit(test_kbd, e.EV_KEY, e.KEY_A, 0)
        ok("LOCAL: мышь и клавиатура пробрасываются в композитор (uinput)")

        # 2. Переключение по правому краю + заморозка курсора + дельты клиенту
        for attempt in range(10):
            rig.ensure_local()
            h, _ = rig.trigger_edge()
            assert 400 <= h["y"] <= 750, h   # rescale(600, 1152, 1080) ~= 562
            n = len(MESSAGES)
            emit(test_mouse, e.EV_REL, e.REL_X, 100)
            try:
                wait_for(lambda h, p: h.get("t") == "pos"
                         and 50 <= h.get("x", -1) <= 250,
                         timeout=0.7, desc="pos x~=100", start=n)
                time.sleep(0.2)
                cx, cy = la.get_cursor_pos()
                if abs(cx - width // 2) <= 2 and abs(cy - height // 2) <= 2:
                    break
            except AssertionError:
                continue   # пользовательское движение вернуло режим — повтор
        else:
            raise AssertionError("REMOTE: дельты/заморозка не подтвердились")
        ok("переход по краю, координаты пересчитаны, курсор заморожен, дельты уходят клиенту")

        # 3. Клики, клавиши, скролл (в REMOTE)
        for attempt in range(5):
            rig.ensure_remote()
            n = len(MESSAGES)
            emit(test_mouse, e.EV_KEY, e.BTN_LEFT, 1)
            emit(test_mouse, e.EV_KEY, e.BTN_LEFT, 0)
            tap(test_kbd, e.KEY_A)
            emit(test_mouse, e.EV_REL, e.REL_WHEEL, -1)
            try:
                wait_for(lambda h, p: h.get("t") == "click" and h["b"] == "left" and h["p"],
                         timeout=1.0, desc="click down", start=n)
                wait_for(lambda h, p: h.get("t") == "click" and h["b"] == "left" and not h["p"],
                         timeout=1.0, desc="click up", start=n)
                wait_for(lambda h, p: h.get("t") == "key" and h["vk"] == 0x41 and h["p"],
                         timeout=1.0, desc="key A down", start=n)
                wait_for(lambda h, p: h.get("t") == "key" and h["vk"] == 0x41 and not h["p"],
                         timeout=1.0, desc="key A up", start=n)
                wait_for(lambda h, p: h.get("t") == "scroll" and h["dy"] == -1,
                         timeout=1.0, desc="scroll", start=n)
                break
            except AssertionError:
                continue
        else:
            raise AssertionError("клики/клавиши/скролл не дошли до клиента")
        ok("клики, клавиши (evdev KEY_A -> VK 0x41), скролл")

        # 4. Возврат по левому краю удалённого экрана
        for attempt in range(5):
            emit(test_mouse, e.EV_REL, e.REL_X, -1000)
            try:
                wait_cursor(lambda pos: pos[0] > width - 150, timeout=1.0,
                            desc=f"возврат курсора к правому краю (~{width - 3})")
                break
            except AssertionError:
                continue
        else:
            raise AssertionError("возврат по противоположному краю не сработал")
        ok("возврат по противоположному краю, курсор у края сервера")

        # rearm: после возврата ввод снова пробрасывается локально
        for attempt in range(5):
            rig.ensure_local()
            emit(test_mouse, e.EV_REL, e.REL_X, -40)
            if has_event(read_events(vm), e.EV_REL, e.REL_X, -40):
                break
        else:
            raise AssertionError("после возврата ввод не пробрасывается")
        ok("LOCAL после возврата: ввод снова пробрасывается (rearm)")

        # 5. F9
        rig.ensure_local()
        n = len(MESSAGES)
        tap(test_kbd, e.KEY_F9)
        wait_for(lambda h, p: h.get("t") == "pos" and h.get("x") == 0,
                 timeout=2.0, desc="F9 -> remote", start=n)
        for attempt in range(5):
            tap(test_kbd, e.KEY_F9)   # если пользователь уже вернул режим —
            try:                      # следующий F9 снова переключит в LOCAL
                wait_cursor(lambda pos: pos[0] > width - 60, timeout=1.0,
                            desc="F9 -> local")
                break
            except AssertionError:
                continue
        else:
            raise AssertionError("F9 не вернул управление локально")
        ok("F9 переключает режимы в обе стороны")

        # 6. Буфер обмена
        subprocess.run(["wl-copy"], input="kvm-тест-123".encode(), check=True)
        wait_for(lambda h, p: h.get("t") == "clip" and h.get("kind") == "text"
                 and p == "kvm-тест-123".encode(), desc="clip text -> клиент")
        ok("буфер: текст сервер -> клиент")

        conn.send_blocking({"t": "clip", "kind": "text"}, "ответ-клиента".encode())
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            out = subprocess.run(["wl-paste", "--no-newline"], capture_output=True)
            if out.stdout == "ответ-клиента".encode():
                break
            time.sleep(0.1)
        else:
            raise AssertionError("буфер: текст клиент -> сервер не записался")
        ok("буфер: текст клиент -> сервер")

        with LOCK:
            clips = sum(1 for h, _ in MESSAGES if h.get("t") == "clip")
        time.sleep(1.2)
        with LOCK:
            clips2 = sum(1 for h, _ in MESSAGES if h.get("t") == "clip")
        assert clips2 == clips, f"эхо буфера: {clips} -> {clips2}"
        ok("буфер: защита от эха (дайджест)")

        from PIL import Image
        import io
        img = Image.new("RGB", (8, 8), (200, 30, 30))
        buf = io.BytesIO()
        img.save(buf, "PNG")
        png = buf.getvalue()
        subprocess.run(["wl-copy", "--type", "image/png"], input=png, check=True)
        wait_for(lambda h, p: h.get("t") == "clip" and h.get("kind") == "image"
                 and p == png, desc="clip image -> клиент")
        ok("буфер: картинка PNG сервер -> клиент")

        # 7. Файлы: Ctrl+Alt+S
        src = tmp / "тестовый файл.bin"
        content = b"kvm-file-content-" * 5000
        src.write_bytes(content)
        subprocess.run(["wl-copy", "--type", "text/uri-list"],
                       input=f"file://{src}".encode(), check=True)
        n = len(MESSAGES)
        emit(test_kbd, e.EV_KEY, e.KEY_LEFTCTRL, 1)
        emit(test_kbd, e.EV_KEY, e.KEY_LEFTALT, 1)
        tap(test_kbd, e.KEY_S)
        emit(test_kbd, e.EV_KEY, e.KEY_LEFTALT, 0)
        emit(test_kbd, e.EV_KEY, e.KEY_LEFTCTRL, 0)
        h, _ = wait_for(lambda h, p: h.get("t") == "file_begin", desc="file_begin", start=n)
        fid, name = h["id"], h["name"]
        assert name == src.name, name
        wait_for(lambda h, p: h.get("t") == "file_end" and h.get("id") == fid,
                 timeout=10, desc="file_end", start=n)
        chunks = []
        with LOCK:
            for hh, pp in MESSAGES[n:]:
                if hh.get("t") == "file_chunk" and hh.get("id") == fid:
                    chunks.append(pp)
        assert b"".join(chunks) == content, "содержимое файла не совпало"
        ok("файлы: Ctrl+Alt+S сервер -> клиент (uri-list)")

        # файл клиент -> сервер
        conn.send_blocking({"t": "file_begin", "id": 999, "name": "from-client.txt",
                            "size": len(content)})
        conn.send_blocking({"t": "file_chunk", "id": 999}, content)
        conn.send_blocking({"t": "file_end", "id": 999})
        deadline = time.monotonic() + 5
        target = dl_dir / "from-client.txt"
        while time.monotonic() < deadline:
            if target.exists() and target.stat().st_size == len(content):
                break
            time.sleep(0.1)
        else:
            raise AssertionError("файл клиент -> сервер не сохранён")
        assert target.read_bytes() == content
        ok("файлы: клиент -> сервер")

        # 8. Ctrl+Alt+Q — выход и освобождение устройств
        emit(test_kbd, e.EV_KEY, e.KEY_LEFTCTRL, 1)
        emit(test_kbd, e.EV_KEY, e.KEY_LEFTALT, 1)
        emit(test_kbd, e.EV_KEY, e.KEY_Q, 1)
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline and server.poll() is None:
            time.sleep(0.1)
        assert server.poll() is not None, "сервер не вышел по Ctrl+Alt+Q"
        ok("Ctrl+Alt+Q: сервер завершился")

        grabbed_ok = False
        for path in evdev.list_devices():
            try:
                dev = evdev.InputDevice(path)
                if e.KEY_A in set(dev.capabilities().get(e.EV_KEY, [])):
                    dev.grab()
                    dev.ungrab()
                    dev.close()
                    grabbed_ok = True
                    break
                dev.close()
            except OSError:
                continue
        assert grabbed_ok, "захват устройств не освободился после выхода"
        ok("после выхода устройства освобождены (grab снимается)")

        print(f"\nВСЕ ПРОВЕРКИ ПРОЙДЕНЫ ({len(PASSED)})")
    finally:
        signal.alarm(0)
        if conn:
            conn.close()
        if server and server.poll() is None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
        for dev in (test_mouse, test_kbd, vm, vk):
            if dev is not None:
                dev.close()
        server_log.close()
        print(f"лог сервера: {tmp / 'server.log'}")


if __name__ == "__main__":
    main()