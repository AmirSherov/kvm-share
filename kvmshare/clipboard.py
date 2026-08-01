"""Общий буфер обмена между двумя ПК: текст и картинки.

Обе стороны опрашивают счётчик изменений буфера (GetClipboardSequenceNumber)
и, увидев новое содержимое, отправляют его партнёру. Чтобы содержимое не
начало ходить по кругу, номер последовательности, возникший после нашей
собственной записи в буфер, запоминается и игнорируется.
"""

import hashlib
import io
import threading
import time

from .winapi import IS_WINDOWS, clipboard_sequence

try:
    import win32clipboard
    import win32con
    HAVE_WIN32 = True
except ImportError:  # pragma: no cover
    HAVE_WIN32 = False

try:
    from PIL import Image
    from PIL.BmpImagePlugin import DibImageFile
    HAVE_PIL = True
except ImportError:  # pragma: no cover
    HAVE_PIL = False

MAX_IMAGE_BYTES = 24 * 1024 * 1024
POLL_INTERVAL = 0.4


def _open_clipboard(attempts=8):
    """Буфер обмена — единоличный ресурс, его часто держит другое приложение."""
    for _ in range(attempts):
        try:
            win32clipboard.OpenClipboard()
            return True
        except Exception:
            time.sleep(0.05)
    return False


def read_clipboard():
    """Вернуть {'kind': 'text'|'image'|'files', ...} либо None."""
    if not (IS_WINDOWS and HAVE_WIN32):
        return None
    if not _open_clipboard():
        return None
    try:
        if win32clipboard.IsClipboardFormatAvailable(win32con.CF_HDROP):
            return {"kind": "files",
                    "files": list(win32clipboard.GetClipboardData(win32con.CF_HDROP))}
        if win32clipboard.IsClipboardFormatAvailable(win32con.CF_UNICODETEXT):
            return {"kind": "text",
                    "text": win32clipboard.GetClipboardData(win32con.CF_UNICODETEXT)}
        if win32clipboard.IsClipboardFormatAvailable(win32con.CF_DIB) and HAVE_PIL:
            return {"kind": "image",
                    "dib": win32clipboard.GetClipboardData(win32con.CF_DIB)}
    except Exception:
        return None
    finally:
        try:
            win32clipboard.CloseClipboard()
        except Exception:
            pass
    return None


def write_text(text):
    if not (IS_WINDOWS and HAVE_WIN32) or not _open_clipboard():
        return False
    try:
        win32clipboard.EmptyClipboard()
        win32clipboard.SetClipboardData(win32con.CF_UNICODETEXT, text)
        return True
    except Exception:
        return False
    finally:
        try:
            win32clipboard.CloseClipboard()
        except Exception:
            pass


def write_dib(dib_bytes):
    if not (IS_WINDOWS and HAVE_WIN32) or not _open_clipboard():
        return False
    try:
        win32clipboard.EmptyClipboard()
        win32clipboard.SetClipboardData(win32con.CF_DIB, dib_bytes)
        return True
    except Exception:
        return False
    finally:
        try:
            win32clipboard.CloseClipboard()
        except Exception:
            pass


def dib_to_png(dib_bytes):
    """DIB из буфера обмена -> PNG для передачи по сети."""
    if not HAVE_PIL:
        return None
    try:
        image = DibImageFile(io.BytesIO(dib_bytes))
        buffer = io.BytesIO()
        image.convert("RGBA" if image.mode == "RGBA" else "RGB").save(buffer, "PNG")
        return buffer.getvalue()
    except Exception:
        return None


def png_to_dib(png_bytes):
    """PNG -> DIB (BMP без 14-байтового файлового заголовка)."""
    if not HAVE_PIL:
        return None
    try:
        image = Image.open(io.BytesIO(png_bytes)).convert("RGB")
        buffer = io.BytesIO()
        image.save(buffer, "BMP")
        return buffer.getvalue()[14:]
    except Exception:
        return None


class ClipboardSync:
    """Фоновая синхронизация буфера обмена в обе стороны."""

    def __init__(self, get_connection, log=print):
        self._get_connection = get_connection
        self._log = log
        self._ignored_sequence = clipboard_sequence()
        self._last_digest = None
        self._running = False
        self._thread = None

    def available(self):
        return IS_WINDOWS and HAVE_WIN32

    def start(self):
        if not self.available():
            self._log("[clip] синхронизация буфера недоступна: нет pywin32")
            return
        self._running = True
        self._thread = threading.Thread(target=self._loop, daemon=True)
        self._thread.start()

    def stop(self):
        self._running = False

    # -- исходящее ---------------------------------------------------------
    def _loop(self):
        while self._running:
            time.sleep(POLL_INTERVAL)
            try:
                self._check_once()
            except Exception as exc:
                self._log(f"[clip] ошибка опроса: {exc}")

    def _check_once(self):
        connection = self._get_connection()
        if connection is None or not connection.alive:
            return
        sequence = clipboard_sequence()
        if sequence == self._ignored_sequence:
            return
        self._ignored_sequence = sequence

        content = read_clipboard()
        if content is None or content["kind"] == "files":
            return  # файлы копируются отдельной горячей клавишей

        if content["kind"] == "text":
            payload = content["text"].encode("utf-8")
            header = {"t": "clip", "kind": "text"}
        else:
            payload = dib_to_png(content["dib"])
            if payload is None:
                return
            if len(payload) > MAX_IMAGE_BYTES:
                self._log(f"[clip] картинка {len(payload) // 1024} КБ — слишком большая")
                return
            header = {"t": "clip", "kind": "image"}

        digest = hashlib.sha1(payload).digest()
        if digest == self._last_digest:
            return
        self._last_digest = digest
        connection.send_blocking(header, payload)
        self._log(f"[clip] отправлено: {content['kind']}, {len(payload)} байт")

    # -- входящее ----------------------------------------------------------
    def apply_remote(self, header, payload):
        kind = header.get("kind")
        if kind == "text":
            ok = write_text(payload.decode("utf-8", "replace"))
        elif kind == "image":
            dib = png_to_dib(payload)
            ok = write_dib(dib) if dib else False
        else:
            return
        if ok:
            # Наша собственная запись не должна улететь обратно партнёру.
            self._last_digest = hashlib.sha1(payload).digest()
            self._ignored_sequence = clipboard_sequence()
            self._log(f"[clip] получено: {kind}, {len(payload)} байт")
