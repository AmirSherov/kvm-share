"""Быстрая отправка файлов между двумя ПК.

Скопируйте файл или папку в проводнике (Ctrl+C) и нажмите Ctrl+Alt+S —
содержимое уедет на второй компьютер в папку загрузок.
"""

import os
import subprocess
import sys
import threading
from pathlib import Path

from .clipboard import read_clipboard

CHUNK_SIZE = 256 * 1024


def default_download_dir():
    if sys.platform != "win32":
        try:
            proc = subprocess.run(["xdg-user-dir", "DOWNLOAD"],
                                  capture_output=True, text=True, timeout=2)
            if proc.returncode == 0 and proc.stdout.strip():
                return Path(proc.stdout.strip()) / "kvm_share"
        except (OSError, subprocess.TimeoutExpired):
            pass
    return Path.home() / "Downloads" / "kvm_share"


def _safe_relative_name(name):
    """Обезвредить имя из сети: без абсолютных путей и выходов вверх."""
    parts = []
    for part in str(name).replace("\\", "/").split("/"):
        part = part.strip()
        if not part or part in (".", "..") or ":" in part:
            continue
        parts.append(part)
    return Path(*parts) if parts else Path("file.bin")


def _unique_path(path):
    if not path.exists():
        return path
    stem, suffix = path.stem, path.suffix
    for index in range(1, 10000):
        candidate = path.with_name(f"{stem} ({index}){suffix}")
        if not candidate.exists():
            return candidate
    return path.with_name(f"{stem}-{os.getpid()}{suffix}")


def _collect(paths):
    """Развернуть список путей в пары (абсолютный путь, относительное имя)."""
    collected = []
    for raw in paths:
        source = Path(raw)
        if source.is_dir():
            root = source.parent
            for current, _dirs, files in os.walk(source):
                for name in files:
                    full = Path(current) / name
                    collected.append((full, full.relative_to(root).as_posix()))
        elif source.is_file():
            collected.append((source, source.name))
    return collected


class FileTransfer:
    def __init__(self, get_connection, download_dir=None, log=print):
        self._get_connection = get_connection
        self.download_dir = Path(download_dir) if download_dir else default_download_dir()
        self._log = log
        self._incoming = {}
        self._next_id = 0
        self._sending = False

    # -- отправка ----------------------------------------------------------
    def send_clipboard_files(self):
        """Вызывается из обработчика горячей клавиши — работу делает поток."""
        if self._sending:
            self._log("[file] предыдущая отправка ещё идёт")
            return
        threading.Thread(target=self._send_clipboard_files, daemon=True).start()

    def _send_clipboard_files(self):
        connection = self._get_connection()
        if connection is None or not connection.alive:
            self._log("[file] нет соединения")
            return

        content = read_clipboard()
        if not content or content["kind"] != "files":
            self._log("[file] в буфере обмена нет файлов "
                      "(скопируйте файл в проводнике через Ctrl+C)")
            return

        items = _collect(content["files"])
        if not items:
            self._log("[file] нечего отправлять")
            return

        self._sending = True
        try:
            for source, name in items:
                self._send_one(connection, source, name)
        finally:
            self._sending = False

    def _send_one(self, connection, source, name):
        try:
            size = source.stat().st_size
        except OSError as exc:
            self._log(f"[file] пропуск {name}: {exc}")
            return

        self._next_id += 1
        transfer_id = self._next_id
        connection.send_blocking({"t": "file_begin", "id": transfer_id,
                                  "name": name, "size": size})
        sent = 0
        try:
            with source.open("rb") as handle:
                while True:
                    chunk = handle.read(CHUNK_SIZE)
                    if not chunk:
                        break
                    if not connection.send_blocking({"t": "file_chunk", "id": transfer_id},
                                                    chunk):
                        self._log(f"[file] обрыв при отправке {name}")
                        return
                    sent += len(chunk)
        except OSError as exc:
            self._log(f"[file] ошибка чтения {name}: {exc}")
            return
        connection.send_blocking({"t": "file_end", "id": transfer_id})
        self._log(f"[file] отправлено: {name} ({sent // 1024} КБ)")

    # -- приём -------------------------------------------------------------
    def handle(self, header, payload):
        kind = header.get("t")
        if kind == "file_begin":
            self._begin(header)
        elif kind == "file_chunk":
            self._chunk(header, payload)
        elif kind == "file_end":
            self._end(header)

    def _begin(self, header):
        target = _unique_path(self.download_dir / _safe_relative_name(header.get("name")))
        try:
            target.parent.mkdir(parents=True, exist_ok=True)
            handle = target.open("wb")
        except OSError as exc:
            self._log(f"[file] не удалось создать {target}: {exc}")
            return
        self._incoming[header.get("id")] = (handle, target, header.get("size", 0))
        self._log(f"[file] приём: {target.name}")

    def _chunk(self, header, payload):
        entry = self._incoming.get(header.get("id"))
        if entry is None:
            return
        try:
            entry[0].write(payload)
        except OSError as exc:
            self._log(f"[file] ошибка записи: {exc}")

    def _end(self, header):
        entry = self._incoming.pop(header.get("id"), None)
        if entry is None:
            return
        handle, target, _size = entry
        try:
            handle.close()
        except OSError:
            pass
        self._log(f"[file] сохранено: {target}")

    def abort_all(self):
        for handle, target, _size in self._incoming.values():
            try:
                handle.close()
            except OSError:
                pass
            self._log(f"[file] приём прерван: {target.name}")
        self._incoming.clear()
