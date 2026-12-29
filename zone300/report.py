"""Звіт із журналу подій."""

import time

from . import losses

# Орієнтовні межі, підібрані за замірами в docs/research.md, а не за стандартом.
NOTICEABLE, BAD = 0.5, 1.0


def calls(events):
    """Збирає дзвінки; заміри в межах дзвінка діляться на відрізки за позначками (mark)."""
    result, current, label = [], None, None
    for e in events:
        kind = e["event"]
        if kind == "mark":
            label = e["text"] or None
        elif kind == "call_start":
            current = {"start": e["t"], "mic_before": e.get("mic_before"), "segments": [], "end": None}
            result.append(current)
        elif kind == "call_sample" and current:
            segments = current["segments"]
            if not segments or segments[-1]["label"] != label:
                segments.append({"label": label, "seconds": 0.0, "losses": []})
            segments[-1]["seconds"] += e["t"] - e["since"]
            segments[-1]["losses"] += e["losses"]
        elif kind == "call_end" and current:
            current["end"] = e
            current = None
    return result


def segment_stats(segment):
    lost = sum(n for _, _, n in segment["losses"])
    return lost, losses.loss_percent(lost, segment["seconds"]), losses.rhythm(segment["losses"])


def hints(end, mic_level):
    out = []
    if end["rhythm_ms"]:
        out.append(
            f"пакети губляться з рівним кроком {end['rhythm_ms']:.0f} мс: канал регулярно забирає "
            "щось інше, наприклад другий підключений пристрій"
        )
    if end["scanning"]:
        out.append("під час дзвінка йшов пошук Bluetooth-пристроїв: закрийте вікно налаштувань Bluetooth")
    if mic_level and end["mic_min"] is not None and end["mic_min"] < mic_level - 10:
        out.append(f"програма знижувала рівень мікрофона до {end['mic_min']}%")
    if end["why"] == "disconnected":
        out.append("дзвінок обірвався разом зі зв'язком")
    return out


def _clock(t):
    return time.strftime("%d.%m %H:%M:%S", time.localtime(t))


def _quality(percent):
    return "добре" if percent < NOTICEABLE else "може бути чутно" if percent < BAD else "погано"


def _rhythm_text(rhythm):
    return f", рівний крок {rhythm[0]:.0f} мс" if rhythm else ""


def render(events, limit, mic_level):
    events = list(events)
    lines = []
    found = calls(events)[-limit:]
    if not found:
        lines.append("Дзвінків у журналі ще немає.")
    for c in found:
        end = c["end"]
        if not end:
            lines.append(f"{_clock(c['start'])}  дзвінок без завершення (триває або службу вбито)")
        else:
            lines.append(
                f"{_clock(c['start'])}  {end['seconds'] / 60:.1f} хв  втрати {end['loss_percent']:.2f}% "
                f"({_quality(end['loss_percent'])})  мікрофон від {end['mic_min']}%  "
                f"сигнал від {end['rssi_min']}"
            )
            lines += [f"    • {h}" for h in hints(end, mic_level)]
        if any(s["label"] for s in c["segments"]):
            for s in c["segments"]:
                lost, percent, rhythm = segment_stats(s)
                lines.append(
                    f"    [{s['label'] or 'без позначки'}] {s['seconds']:.0f} с: "
                    f"втрачено {lost}, {percent:.2f}%{_rhythm_text(rhythm)}"
                )
    drops = [e for e in events if e["event"] == "disconnected"][-limit:]
    if drops:
        lines += ["", "Від'єднання:"]
    for e in drops:
        where = "посеред дзвінка" if e["in_call"] else (
            f"через {e['idle_seconds'] / 60:.1f} хв без звуку" if e["idle_seconds"] is not None else ""
        )
        lines.append(f"{_clock(e['t'])}  {REASONS.get(e['reason'], e['reason'])}  {where}".rstrip())
    return "\n".join(lines)


REASONS = {
    "timeout": "зв'язок обірвався",
    "remote": "від'єдналися самі навушники",
    "local": "від'єднано з комп'ютера",
    "stalled": "канал завис",
    "suspend": "комп'ютер заснув",
    "authentication": "помилка автентифікації",
    "unknown": "причина невідома",
}
