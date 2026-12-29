"""Доступ до ядра, PipeWire і hcitool. Усе працює без root."""

import fcntl
import os
import re
import socket
import struct
import subprocess

HCIGETCONNLIST = 0x800448D4
ESCO_LINKS = (0, 2)  # SCO, eSCO
ACL_LINK = 1
LOG_NORMAL = "2"
LOG_LOSSES = "2,spa.bluez5.source.media:4"


def _run(*cmd):
    env = {**os.environ, "LC_ALL": "C"}
    try:
        r = subprocess.run(cmd, check=False, capture_output=True, text=True, timeout=3, env=env)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return r.stdout if r.returncode == 0 else None


def parse_links(buf):
    """struct hci_conn_list_req → [(MAC, тип, чи з'єднання ініціював комп'ютер)]."""
    count = struct.unpack_from("<HH", buf)[1]
    links = []
    for i in range(count):
        _, addr, kind, out, _, _ = struct.unpack_from("<H6sBBHI", buf, 4 + 16 * i)
        links.append((":".join(f"{b:02X}" for b in reversed(addr)), kind, bool(out)))
    return links


def links(adapter=0, limit=20):
    buf = bytearray(struct.pack("<HH", adapter, limit) + bytes(16 * limit))
    with socket.socket(socket.AF_BLUETOOTH, socket.SOCK_RAW, socket.BTPROTO_HCI) as s:
        fcntl.ioctl(s.fileno(), HCIGETCONNLIST, buf)
    return parse_links(buf)


def link_stalled():
    """Чи ядро щойно саме закрило завислий канал. BlueZ показує це як від'єднання з комп'ютера."""
    return bool(_run("journalctl", "-k", "-q", "-o", "cat", "--since=-15s", "--grep=stalled connection"))


def rssi(address):
    m = re.search(r"value: (-?\d+)", _run("hcitool", "rssi", address) or "")
    return int(m[1]) if m else None


def pick_node(listing, prefix, address):
    """Ім'я вузла навушників у виводі `pactl list ... short`."""
    wanted = (address.upper(), address.upper().replace(":", "_"))
    for line in listing.splitlines():
        name = line.split("\t")[1] if "\t" in line else ""
        if name.startswith(prefix) and not name.endswith(".monitor") and any(w in name.upper() for w in wanted):
            return name
    return None


def mic_source(address):
    return pick_node(_run("pactl", "list", "sources", "short") or "", "bluez_input", address)


def speaker_sink(address):
    return pick_node(_run("pactl", "list", "sinks", "short") or "", "bluez_output", address)


def defaults():
    """(типовий вихід, типовий мікрофон)."""
    return tuple((_run("pactl", f"get-default-{kind}") or "").strip() or None for kind in ("sink", "source"))


def set_defaults(sink, source):
    ok = _run("pactl", "set-default-sink", sink) is not None
    return _run("pactl", "set-default-source", source) is not None and ok


def mic_level(source):
    m = re.search(r"(\d+)%", _run("pactl", "get-source-volume", source) or "")
    return int(m[1]) if m else None


def set_mic_level(source, percent):
    return _run("pactl", "set-source-volume", source, f"{percent}%") is not None


def set_wireplumber_log(level):
    return _run("wpctl", "set-log-level", level) is not None
