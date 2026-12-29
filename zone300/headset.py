"""Налаштування, що зберігаються в самих навушниках.

Викликати можна лише те, що є в ALLOWED: у тих самих функцій протоколу поруч лежать
скидання до заводських налаштувань і оновлення прошивки (docs/protocol.md).
"""

import json
import time
from dataclasses import dataclass

from . import system
from .centurion import Link, ProtocolError

ROOT, FEATURES = 0x0000, 0x0001
INFO, BATTERY, SLEEP, EQUALIZER = 0x0100, 0x0104, 0x0108, 0x0201
AUDIO, HOSTS, MISC = 0x0500, 0x0501, 0x0502

READS = {
    (ROOT, 0), (ROOT, 1), (FEATURES, 0), (FEATURES, 1), (INFO, 1), (BATTERY, 0),
    (SLEEP, 0), (EQUALIZER, 0), (AUDIO, 2), (HOSTS, 0), (MISC, 2), (MISC, 5),
}
WRITES = {(SLEEP, 1), (EQUALIZER, 1), (AUDIO, 3), (MISC, 3), (MISC, 6)}
ALLOWED = READS | WRITES

SLEEP_CHOICES = (5, 10, 15, 30, 60, 120, 180, 240, 0)  # хвилини, 0 — ніколи; як у Logi Tune
BANDS = 5
PING = 0x5A


class Busy(Exception):
    """Зараз навушники чіпати не можна."""


@dataclass(frozen=True)
class Setting:
    title: str
    feature: int
    get: int
    set: int
    size: int  # довжина відповіді; інша означає невідомий формат, тоді не пишемо
    decode: object
    encode: object  # (нове значення, поточні байти) → байти


def _check(value, ok, text):
    if not ok:
        raise ValueError(text)
    return value


def _encode_sleep(value, _raw):
    _check(value, value in SLEEP_CHOICES, f"таймер сну: одне з {SLEEP_CHOICES}, хвилин")
    return bytes([value])


def _encode_sidetone(value, _raw):
    return bytes([_check(value, 0 <= value <= 10, "власний голос: від 0 до 10")])


def _encode_flag(value, _raw):
    return bytes([bool(value)])


def _decode_equalizer(raw):
    return [round((b - 256 if b > 127 else b) * 100 / 127) for b in raw[1:]]


def _encode_equalizer(value, raw):
    ok = len(value) == BANDS and all(-100 <= v <= 100 for v in value)
    _check(value, ok, f"еквалайзер: {BANDS} чисел від -100 до 100")
    # Перший байт — номер пресета у навушниках; Logi Tune передає його разом зі смугами.
    return raw[:1] + bytes(round(v * 127 / 100) & 0xFF for v in value)


def _flag(raw):
    return bool(raw[0])


SETTINGS = {
    "sleep": Setting("Вимикатися без звуку через", SLEEP, 0, 1, 1, lambda raw: raw[0], _encode_sleep),
    "sidetone": Setting("Чути власний голос", AUDIO, 2, 3, 1, lambda raw: raw[0] & 0x0F, _encode_sidetone),
    "voice": Setting("Голосові підказки", MISC, 2, 3, 1, _flag, _encode_flag),
    "rotate_mute": Setting("Вимикати мікрофон поворотом", MISC, 5, 6, 1, _flag, _encode_flag),
    "equalizer": Setting(
        "Еквалайзер", EQUALIZER, 0, 1, 1 + BANDS, _decode_equalizer, _encode_equalizer),
}


def in_call(address):
    return any(a == address and kind in system.ESCO_LINKS for a, kind, _ in system.links())


class Headset:
    """Коротке з'єднання з навушниками: відкрити, прочитати чи записати, закрити."""

    def __init__(self, address, backup=None, connect=Link, busy=in_call):
        if busy(address):
            raise Busy("Триває дзвінок. Налаштування навушників доступні після нього.")
        self.backup = backup
        self.indexes = {ROOT: 0}
        self.link = connect(address)
        try:
            if self.call(ROOT, 1, bytes([PING]))[2:3] != bytes([PING]):
                raise ProtocolError("навушники відповіли не за протоколом")
        except BaseException:
            self.close()
            raise

    def close(self):
        self.link.close()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def call(self, feature, function, params=b""):
        if (feature, function) not in ALLOWED:
            raise PermissionError(f"виклик {feature:#06x}/{function} заборонено")
        if (feature, function) in WRITES and not params:
            raise PermissionError("запис без параметрів псує налаштування навушників")
        if feature not in self.indexes:
            reply = self.call(ROOT, 0, feature.to_bytes(2, "big"))
            self.indexes[feature] = reply[0] if reply else 0
        index = self.indexes[feature]
        if feature != ROOT and index == 0:
            raise ProtocolError("навушники цього не підтримують")
        return self.link.call_index(index, function, params)

    def _raw(self, name):
        s = SETTINGS[name]
        raw = self.call(s.feature, s.get)
        if len(raw) != s.size:
            raise ProtocolError(f"{s.title}: невідомий формат {raw.hex()}")
        return raw

    def read(self):
        """Усе, що вдалося прочитати. Непідтримуване просто відсутнє."""
        values, raws = {}, {}
        for name, setting in SETTINGS.items():
            try:
                raws[name] = self._raw(name)
                values[name] = setting.decode(raws[name])
            except ProtocolError:
                continue
        for name, feature, function in (("battery", BATTERY, 0), ("hosts", HOSTS, 0)):
            try:
                values[name] = self.call(feature, function)[0]
            except (ProtocolError, IndexError):
                continue
        self._save_backup(raws)
        return values

    def _save_backup(self, raws):
        """Перші прочитані значення лишаються назавжди — до них можна повернутися."""
        if not self.backup or self.backup.exists() or not raws:
            return
        self.backup.parent.mkdir(parents=True, exist_ok=True)
        saved = {"t": time.time(), **{name: raw.hex() for name, raw in raws.items()}}
        self.backup.write_text(json.dumps(saved) + "\n")

    def write(self, name, value):
        """Записує й перечитує. Повертає значення, яке справді лежить у навушниках."""
        setting = SETTINGS[name]
        if self.backup and not self.backup.exists():
            self.read()
        before = self._raw(name)
        wanted = setting.encode(value, before)
        if wanted != before:
            self.call(setting.feature, setting.set, wanted)
            after = self._raw(name)
            if setting.decode(after) != setting.decode(wanted):
                raise ProtocolError(f"{setting.title}: навушники не прийняли значення")
            before = after
        return setting.decode(before)
