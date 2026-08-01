"""Транспорт: кадры «JSON-заголовок + бинарный payload» поверх TCP.

Формат кадра:
    [4 байта: длина заголовка][4 байта: длина payload][заголовок JSON][payload]

Отправка идёт через очередь и отдельный поток-писатель. Это принципиально:
события ввода кладутся в очередь прямо из low-level хука Windows, и хук
не имеет права блокироваться на сети — иначе подвиснет ввод во всей системе.
"""

import json
import queue
import socket
import struct
import threading

_FRAME_HEADER = struct.Struct("!II")
_MAX_HEADER = 1 << 20        # 1 МБ на заголовок — с огромным запасом
_MAX_PAYLOAD = 64 << 20      # 64 МБ на один кадр


def encode(header, payload=b""):
    blob = json.dumps(header, separators=(",", ":")).encode("utf-8")
    return _FRAME_HEADER.pack(len(blob), len(payload)) + blob + payload


def configure_socket(sock):
    """Отключить алгоритм Нейгла — иначе мышь будет ощутимо запаздывать."""
    sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)


class Connection:
    """Двусторонний канал поверх уже установленного сокета."""

    def __init__(self, sock, queue_size=8192):
        configure_socket(sock)
        self.sock = sock
        self.alive = True
        self._queue = queue.Queue(maxsize=queue_size)
        self._writer = threading.Thread(target=self._write_loop, daemon=True)
        self._writer.start()

    # -- отправка ----------------------------------------------------------
    def send(self, header, payload=b""):
        """Неблокирующая отправка. Безопасна для вызова из хука ввода."""
        if not self.alive:
            return False
        try:
            self._queue.put_nowait(encode(header, payload))
            return True
        except queue.Full:
            return False

    def send_blocking(self, header, payload=b"", timeout=30.0):
        """Отправка объёмных данных (файлы, картинки) — можно подождать."""
        if not self.alive:
            return False
        try:
            self._queue.put(encode(header, payload), timeout=timeout)
            return True
        except queue.Full:
            return False

    def _write_loop(self):
        while True:
            frame = self._queue.get()
            if frame is None:
                break
            try:
                self.sock.sendall(frame)
            except OSError:
                self.alive = False
                break

    # -- приём -------------------------------------------------------------
    def messages(self):
        """Генератор кортежей (header, payload) до обрыва соединения."""
        try:
            while True:
                head = self._recv_exact(_FRAME_HEADER.size)
                if head is None:
                    return
                header_len, payload_len = _FRAME_HEADER.unpack(head)
                if header_len > _MAX_HEADER or payload_len > _MAX_PAYLOAD:
                    return  # рассинхрон или мусор в потоке
                raw_header = self._recv_exact(header_len)
                if raw_header is None:
                    return
                payload = b""
                if payload_len:
                    payload = self._recv_exact(payload_len)
                    if payload is None:
                        return
                try:
                    header = json.loads(raw_header.decode("utf-8"))
                except (ValueError, UnicodeDecodeError):
                    continue
                yield header, payload
        finally:
            self.alive = False

    def _recv_exact(self, size):
        chunks = []
        remaining = size
        while remaining:
            try:
                chunk = self.sock.recv(min(remaining, 65536))
            except OSError:
                return None
            if not chunk:
                return None
            chunks.append(chunk)
            remaining -= len(chunk)
        return b"".join(chunks)

    # -- завершение --------------------------------------------------------
    def close(self):
        self.alive = False
        try:
            self._queue.put_nowait(None)
        except queue.Full:
            pass
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        try:
            self.sock.close()
        except OSError:
            pass
