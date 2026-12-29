import argparse
import json
import subprocess
import sys
import time

from . import __version__, config, report
from .store import Store


def _minutes(text):
    value = float(text)
    if value <= 0:
        raise argparse.ArgumentTypeError("потрібне додатне число хвилин")
    return value


def main(argv=None):
    p = argparse.ArgumentParser(prog="zone300", description="Навушники Logitech Zone 300 під Linux")
    p.add_argument("--version", action="version", version=__version__)
    sub = p.add_subparsers(dest="cmd", required=True, metavar="команда")
    sub.add_parser("status", help="стан служби й навушників")
    r = sub.add_parser("report", help="якість дзвінків і від'єднання")
    r.add_argument("-n", type=int, default=10, help="скільки останніх показати (10)")
    e = sub.add_parser("events", help="сирі події журналу, JSON")
    e.add_argument("-n", type=int, default=30)
    m = sub.add_parser("mark", help="позначити умови досліду: zone300 mark телефон вимкнено")
    m.add_argument("text", nargs="*", help="без тексту — прибрати позначку")
    s = sub.add_parser("pause", help="не підключати навушники автоматично")
    s.add_argument("minutes", nargs="?", type=_minutes, help="на скільки хвилин; без числа — до resume")
    sub.add_parser("resume", help="знову підключати автоматично")
    sub.add_parser("daemon", help="запустити службу (це робить systemd)")
    a = p.parse_args(argv)

    try:
        cfg = config.load()
    except ValueError as err:
        sys.exit(f"zone300: {err}")
    store = Store(config.state_dir(), cfg.keep_mb << 20)
    paused = store.dir / "paused"

    if a.cmd == "daemon":
        from .daemon import Daemon

        Daemon(cfg, store).run()
    elif a.cmd == "report":
        print(report.render(store.read(), max(1, a.n), cfg.mic_level))
    elif a.cmd == "events":
        for record in list(store.read())[-max(1, a.n):]:
            print(json.dumps(record, ensure_ascii=False))
    elif a.cmd == "mark":
        store.write("mark", text=" ".join(a.text))
        print("Позначку записано." if a.text else "Позначку прибрано.")
    elif a.cmd == "pause":
        paused.write_text(str(time.time() + a.minutes * 60) if a.minutes else "")
        print(f"Автопідключення вимкнено{f' на {a.minutes:g} хв' if a.minutes else ''}.")
    elif a.cmd == "resume":
        paused.unlink(missing_ok=True)
        print("Автопідключення ввімкнено.")
    elif a.cmd == "status":
        cmd = ["systemctl", "--user", "is-active", "zone300"]
        state = subprocess.run(cmd, check=False, capture_output=True, text=True).stdout.strip()
        print("Служба:", "працює" if state == "active" else f"не працює ({state})")
        print("Автопідключення:", "вимкнено" if paused.exists() or not cfg.autoconnect else "ввімкнено")
        last = None
        for record in store.read():
            if record["event"] in ("connected", "disconnected", "call_start", "call_end"):
                last = record
        if last:
            print("Остання подія:", time.strftime("%d.%m %H:%M:%S", time.localtime(last["t"])), last["event"])
        print("Журнал:", store.path)
    return 0
