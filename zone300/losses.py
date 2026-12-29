"""Розбір діагностики PipeWire про голосовий канал і статистика втрат.

PipeWire нумерує голосові пакети mSBC (один на 7,5 мс) і пише в журнал кожен пропуск:
    ... decode_data]: 0x...: lost packets:1 (51720 -> 51721)
Сам звук сюди не потрапляє.
"""

import re
from collections import Counter
from dataclasses import dataclass, field
from itertools import pairwise

PACKET_S = 0.0075
SEQ_MOD = 1 << 16
STARTUP_S = 1.0  # перша секунда з'єднання завжди з помилками, це не втрати

_LOST = re.compile(r"lost packets:(\d+) \((\d+) -> (\d+)\)")


@dataclass
class Window:
    """Лічильники за проміжок часу."""

    losses: list = field(default_factory=list)  # [час, номер пакета, скільки втрачено]
    plc: int = 0  # пакети, які PipeWire домалював замість втрачених
    decode_errors: int = 0
    underruns: int = 0

    @property
    def lost(self):
        return sum(n for _, _, n in self.losses)

    def feed(self, ts, message):
        if "spa.bluez5.source.media" not in message:
            return
        m = _LOST.search(message)
        if m:
            self.losses.append([round(ts, 3), int(m[2]), int(m[1])])
        elif "produced PLC audio" in message:
            self.plc += 1
        elif "failed to decode data" in message:
            self.decode_errors += 1
        elif "underrun" in message:
            self.underruns += 1


def loss_percent(lost, seconds):
    return 100 * lost * PACKET_S / seconds if seconds > 0 else 0.0


def rhythm(losses, min_events=10, min_share=0.4):
    """Чи губляться пакети з однаковим кроком.

    Повертає (період у мс, частка проміжків із цим кроком) або None. Радіозавади дають
    випадкові проміжки; сталий крок означає, що канал регулярно забирає щось інше.
    """
    seqs = [seq for _, seq, _ in losses]
    gaps = [(b - a) % SEQ_MOD for a, b in pairwise(seqs)]
    if len(losses) < min_events:
        return None
    # Проміжки до 10 пакетів — це одна серія завад, а не ритм.
    counts = Counter(g for g in gaps if g >= 10)
    if not counts:
        return None

    def near(g):
        return counts[g - 1] + counts[g] + counts[g + 1]

    best = max(counts, key=lambda g: (near(g), counts[g]))
    share = near(best) / len(gaps)
    if share < min_share:
        return None
    mean = sum(g * counts[g] for g in (best - 1, best, best + 1)) / near(best)
    return round(mean * PACKET_S * 1000, 1), round(share, 2)
