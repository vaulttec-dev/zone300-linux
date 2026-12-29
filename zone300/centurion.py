"""Протокол Centurion через послідовний порт Bluetooth (RFCOMM).

Кадр: 13 | A0 + старші 4 біти довжини | молодші 8 біт | повідомлення | CRC-16 (молодший байт перший)
Повідомлення: 00 | індекс функції | номер виклику << 4 | мітка програми | параметри
Помилка: 00 | FF | індекс | виклик і мітка | код
Звідки це відомо — docs/protocol.md.
"""

import socket
import time

HEADER, FLAGS = 0x13, 0xA0
SOFTWARE_ID = 0x0D
OVERHEAD = 5
SERIAL_CHANNEL = 6


class ProtocolError(Exception):
    pass


def crc16(data):
    crc = 0xFFFF
    for byte in data:
        crc ^= byte
        for _ in range(8):
            crc = (crc >> 1) ^ 0x8408 if crc & 1 else crc >> 1
    return crc


def pack(message):
    if len(message) > 0xFFF:
        raise ValueError("задовге повідомлення")
    head = bytes([HEADER, FLAGS | len(message) >> 8, len(message) & 0xFF]) + bytes(message)
    return head + crc16(head).to_bytes(2, "little")


def unpack(buffer):
    """Вибирає цілі кадри з потоку. Повертає (повідомлення, залишок)."""
    messages = []
    while True:
        start = buffer.find(HEADER)
        if start < 0:
            return messages, b""
        buffer = buffer[start:]
        if len(buffer) < 3:
            return messages, buffer
        size = OVERHEAD + ((buffer[1] & 0x0F) << 8 | buffer[2])
        if buffer[1] & 0xF0 != FLAGS:
            buffer = buffer[1:]
            continue
        if len(buffer) < size:
            return messages, buffer
        if crc16(buffer[: size - 2]) != int.from_bytes(buffer[size - 2 : size], "little"):
            buffer = buffer[1:]
            continue
        messages.append(buffer[3 : size - 2])
        buffer = buffer[size:]


class Link:
    def __init__(self, address, channel=SERIAL_CHANNEL, timeout=2.0):
        self.timeout = timeout
        self.buffer = b""
        self.sock = socket.socket(socket.AF_BLUETOOTH, socket.SOCK_STREAM, socket.BTPROTO_RFCOMM)
        self.sock.settimeout(8)
        try:
            self.sock.connect((address, channel))
        except OSError:
            self.sock.close()
            raise

    def close(self):
        self.sock.close()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def call_index(self, index, function, params=b""):
        call = function << 4 | SOFTWARE_ID
        self.sock.sendall(pack(bytes([0, index, call]) + bytes(params)))
        deadline = time.monotonic() + self.timeout
        while (left := deadline - time.monotonic()) > 0:
            self.sock.settimeout(left)
            try:
                chunk = self.sock.recv(1024)
            except TimeoutError:
                break
            if not chunk:
                raise ProtocolError("навушники закрили канал")
            messages, self.buffer = unpack(self.buffer + chunk)
            for m in messages:
                if len(m) >= 5 and m[1] == 0xFF and m[2] == index and m[3] == call:
                    raise ProtocolError(f"навушники відповіли помилкою {m[4]:#04x}")
                if len(m) >= 3 and m[1] == index and m[2] == call:
                    return m[3:]
        raise ProtocolError("навушники не відповіли")
