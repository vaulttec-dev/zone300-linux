"""Журнал подій: один JSON на рядок, з обертанням файлів. Звуку в ньому немає."""

import json
import os
import time

KEEP = 3  # скільки старих файлів тримати


class Store:
    def __init__(self, directory, max_bytes=5 << 20):
        self.dir = directory
        self.path = directory / "events.jsonl"
        self.max_bytes = max_bytes
        directory.mkdir(parents=True, exist_ok=True, mode=0o700)

    def _old(self, i):
        return self.path.with_name(f"events.{i}.jsonl")

    def _rotate(self):
        for i in range(KEEP, 1, -1):
            if self._old(i - 1).exists():
                os.replace(self._old(i - 1), self._old(i))
        os.replace(self.path, self._old(1))

    def write(self, event, **data):
        record = {"t": round(time.time(), 3), "event": event, **data}
        line = json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n"
        if self.path.exists() and self.path.stat().st_size + len(line) > self.max_bytes:
            self._rotate()
        # O_APPEND: служба й команда mark можуть писати одночасно.
        fd = os.open(self.path, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
        try:
            os.write(fd, line.encode())
        finally:
            os.close(fd)
        return record

    def read(self):
        for path in [self._old(i) for i in range(KEEP, 0, -1)] + [self.path]:
            try:
                lines = path.read_text().splitlines()
            except FileNotFoundError:
                continue
            for line in lines:
                try:
                    yield json.loads(line)
                except json.JSONDecodeError:
                    continue  # обірваний рядок після збою живлення
