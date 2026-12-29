"""Служба: підключає навушники, стежить за дзвінками й пише подробиці в журнал."""

import json
import os
import signal
import subprocess
import sys
import time

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

from . import __version__, bluez, config, losses, system
from .bluez import BLUEZ, DEVICE
from .policy import ReconnectPolicy

ADAPTER = "org.bluez.Adapter1"
BATTERY = "org.bluez.Battery1"
TRANSPORT = "org.bluez.MediaTransport1"
AUDIO_SOURCE_UUID = "0000110a"  # з'являється на адаптері, коли PipeWire готовий приймати звук
TICK_S = 3
BUSY = ("InProgress", "busy", "in progress", "AlreadyConnected")


def log(text):
    print(text, file=sys.stderr, flush=True)


class Follower:
    """journalctl -f, рядки якого приходять у головний цикл."""

    def __init__(self, args, on_message):
        self.on_message = on_message
        self.buffer = b""
        self.proc = subprocess.Popen(
            ["journalctl", "-f", "-n0", "-o", "json", "--output-fields=MESSAGE", *args],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        fd = self.proc.stdout.fileno()
        os.set_blocking(fd, False)
        self.watch = GLib.io_add_watch(
            fd, GLib.PRIORITY_DEFAULT, GLib.IOCondition.IN | GLib.IOCondition.HUP, self._ready
        )

    def _ready(self, _fd, _condition):
        try:
            chunk = self.proc.stdout.read()
        except BlockingIOError:
            return True
        if not chunk:
            if chunk is None:
                return True
            self.watch = None
            return False
        *lines, self.buffer = (self.buffer + chunk).split(b"\n")
        for line in lines:
            try:
                entry = json.loads(line)
                message = entry["MESSAGE"]
                ts = int(entry["__REALTIME_TIMESTAMP"]) / 1e6
            except (ValueError, KeyError):
                continue
            if isinstance(message, str):
                self.on_message(ts, message)
        return True

    def stop(self):
        if self.watch:
            GLib.source_remove(self.watch)
            self.watch = None
        self.proc.terminate()
        try:
            self.proc.wait(2)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        self.proc.stdout.close()


class Call:
    """Один дзвінок: від появи голосового каналу до його зникнення."""

    def __init__(self, now):
        self.started = self.window_started = now
        self.window = losses.Window()
        self.all = losses.Window()
        self.kernel_corrupted = 0
        self.mic_min = self.mic_last = None
        self.rssi = []
        self.scanning = False

    def feed(self, ts, message):
        if ts < self.started + losses.STARTUP_S:
            return
        self.window.feed(ts, message)
        self.all.feed(ts, message)

    def feed_kernel(self, _ts, message):
        if "corrupted SCO packet" in message:
            self.kernel_corrupted += 1

    def summary(self, now):
        seconds = max(0.0, now - self.started - losses.STARTUP_S)
        rhythm = losses.rhythm(self.all.losses)
        return {
            "seconds": round(now - self.started, 1),
            "lost": self.all.lost,
            "loss_percent": round(losses.loss_percent(self.all.lost, seconds), 2),
            "rhythm_ms": rhythm[0] if rhythm else None,
            "rhythm_share": rhythm[1] if rhythm else None,
            "plc": self.all.plc,
            "decode_errors": self.all.decode_errors,
            "underruns": self.all.underruns,
            "kernel_corrupted": self.kernel_corrupted,
            "mic_min": self.mic_min,
            "rssi_min": min(self.rssi) if self.rssi else None,
            "scanning": self.scanning,
        }


class Daemon:
    def __init__(self, cfg, store):
        self.cfg = cfg
        self.config_changed = config.modified()
        self.store = store
        self.policy = ReconnectPolicy(cfg.max_interval)
        self.loop = GLib.MainLoop()
        self.bus = Gio.bus_get_sync(Gio.BusType.SYSTEM)
        self.device = None  # шлях D-Bus
        self.address = None
        self.is_connected = False
        self.reason = None
        self.connecting = False
        self.sleeping = False
        self.last_audio = None
        self.call = None
        self.followers = []
        self.route_until = 0  # доки чекати на появу навушників у PipeWire, щоб зробити їх типовими

    # --- D-Bus ---

    def _get(self, path, iface, prop):
        try:
            return self.bus.call_sync(
                BLUEZ, path, "org.freedesktop.DBus.Properties", "Get",
                GLib.Variant("(ss)", (iface, prop)), None, Gio.DBusCallFlags.NONE, 3000,
            ).unpack()[0]
        except GLib.Error:
            return None

    def _find_device(self):
        try:
            path, dev = bluez.pick(bluez.objects(self.bus), self.cfg)
        except GLib.Error as e:
            log(f"BlueZ не відповідає: {e.message}")
            return False
        if not path:
            return False
        self.device, self.address = path, dev["Address"]
        self.is_connected = bool(dev.get("Connected"))
        return True

    @property
    def adapter(self):
        return self.device.rsplit("/", 1)[0]

    def _battery(self):
        return self._get(self.device, BATTERY, "Percentage")

    def _on_properties(self, _bus, _sender, path, _iface, _signal, args):
        iface, changed, _ = args.unpack()
        if not self.device:
            return
        powered_on = path == self.adapter and iface == ADAPTER and changed.get("Powered")
        if powered_on and not self.is_connected and not self.sleeping and self.cfg.autoconnect:
            self.policy.started(time.monotonic())
        if not path.startswith(self.device):
            return
        if iface == DEVICE and "Connected" in changed:
            if changed["Connected"]:
                self._connected()
            else:
                # Причину BlueZ надсилає окремим сигналом поруч із цим; чекаємо на неї.
                GLib.timeout_add(700, self._disconnected, self.sleeping)
        elif iface == TRANSPORT and "State" in changed:
            self.last_audio = time.time()

    def _on_disconnect_reason(self, _bus, _sender, path, _iface, _signal, args):
        if path == self.device:
            self.reason = args.unpack()[0].rsplit(".", 1)[-1].lower()

    def _on_sleep(self, _bus, _sender, _path, _iface, _signal, args):
        self.sleeping = args.unpack()[0]
        self.store.write("suspend" if self.sleeping else "resume")
        if self.sleeping:
            self._end_call("suspend")
            self.policy.connected()
        elif not self.is_connected and self.cfg.autoconnect:
            self.policy.resumed(time.monotonic())

    # --- з'єднання ---

    def _connected(self):
        if self.is_connected:
            return
        self.is_connected, self.reason = True, None
        self.last_audio = time.time()
        self.policy.connected()
        self.route_until = time.monotonic() + 30
        self.store.write("connected", battery=self._battery(), by=self._initiator())
        log("навушники підключено")

    def _route(self):
        """Після підключення система часом лишає звук на іншому пристрої. Виправляємо один раз."""
        sink, source = system.speaker_sink(self.address), system.mic_source(self.address)
        if not sink or not source:
            return
        self.route_until = 0
        before = system.defaults()
        if before != (sink, source):
            ok = system.set_defaults(sink, source)
            self.store.write("made_default", ok=ok, sink_before=before[0], source_before=before[1])
            log("навушники стали типовим пристроєм" if ok else "не вдалося зробити навушники типовими")

    def _initiator(self):
        try:
            for addr, kind, out in system.links(self._adapter_index()):
                if addr == self.address and kind == system.ACL_LINK:
                    return "pc" if out else "headset"
        except OSError:
            pass
        return None

    def _disconnected(self, by_sleep):
        if self._get(self.device, DEVICE, "Connected"):
            return False  # встигли підключитися знову
        if not self.is_connected:
            return False
        self.is_connected = False
        reason, self.reason = self.reason or "unknown", None
        if reason == "local" and system.link_stalled():
            reason = "stalled"
        in_call = self.call is not None
        idle = None if in_call or not self.last_audio else round(time.time() - self.last_audio)
        self._end_call("disconnected")
        self.store.write("disconnected", reason=reason, in_call=in_call, idle_seconds=idle)
        log(f"навушники від'єднано: {reason}")
        if self.cfg.autoconnect and not self.sleeping:
            if by_sleep:  # обробляємо вже після пробудження
                self.policy.resumed(time.monotonic())
            else:
                self.policy.disconnected(reason, time.monotonic())
        return False

    def _paused(self):
        path = self.store.dir / "paused"
        try:
            until = float(path.read_text() or 0)
        except FileNotFoundError:
            return False
        except ValueError:
            until = 0
        if until and time.time() > until:
            path.unlink(missing_ok=True)
            return False
        return True

    def _try_connect(self):
        now = time.monotonic()
        powered = self._get(self.adapter, ADAPTER, "Powered")
        uuids = self._get(self.adapter, ADAPTER, "UUIDs") or []
        if not powered or not any(u.startswith(AUDIO_SOURCE_UUID) for u in uuids):
            self.policy.failed(now, busy=True)  # звук ще не готовий, інакше буде помилка BlueZ
            return
        self.connecting = True
        self.bus.call(
            BLUEZ, self.device, DEVICE, "Connect", None, None,
            Gio.DBusCallFlags.NONE, 40000, None, self._connect_done,
        )

    def _connect_done(self, bus, result):
        self.connecting = False
        try:
            bus.call_finish(result)
            self.store.write("connect_attempt", ok=True)
        except GLib.Error as e:
            busy = any(b in e.message for b in BUSY)
            self.store.write("connect_attempt", ok=False, error=e.message.rsplit(": ", 1)[-1])
            if not self.is_connected:
                self.policy.failed(time.monotonic(), busy)

    # --- дзвінок ---

    def _adapter_index(self):
        return int(self.adapter.rsplit("hci", 1)[1])

    def _voice_link(self):
        try:
            return any(
                addr == self.address and kind in system.ESCO_LINKS
                for addr, kind, _ in system.links(self._adapter_index())
            )
        except OSError:
            return False

    def _start_call(self):
        self.call = Call(time.time())
        self.followers = [
            Follower(["--user", "-u", "wireplumber"], self.call.feed),
            Follower(["-k", "--grep=SCO"], self.call.feed_kernel),
        ]
        system.set_wireplumber_log(system.LOG_LOSSES)
        source = system.mic_source(self.address)
        before = system.mic_level(source) if source else None
        if source and self.cfg.mic_level and before != self.cfg.mic_level:
            system.set_mic_level(source, self.cfg.mic_level)
        sink, default_source = system.defaults()
        self.store.write(
            "call_start", mic_before=before, battery=self._battery(),
            default_is_headset=default_source == source and sink == system.speaker_sink(self.address),
        )
        log("дзвінок почався")

    def _sample(self, now, source=None):
        call = self.call
        source = source or system.mic_source(self.address)
        mic = system.mic_level(source) if source else None
        if mic is not None:
            call.mic_min = mic if call.mic_min is None else min(call.mic_min, mic)
        signal_level = system.rssi(self.address)
        if signal_level is not None:
            call.rssi.append(signal_level)
        scanning = bool(self._get(self.adapter, ADAPTER, "Discovering"))
        call.scanning |= scanning
        w = call.window
        self.store.write(
            "call_sample", since=round(call.window_started, 3), losses=w.losses, lost=w.lost,
            plc=w.plc, decode_errors=w.decode_errors, underruns=w.underruns,
            rssi=signal_level, mic=mic, scanning=scanning,
        )
        call.window, call.window_started = losses.Window(), now

    def _end_call(self, why):
        if not self.call:
            return
        now = time.time()
        if now - self.call.window_started >= 1:
            self._sample(now)
        for f in self.followers:
            f.stop()
        system.set_wireplumber_log(system.LOG_NORMAL)
        summary = self.call.summary(now)
        self.call, self.followers = None, []
        self.last_audio = now
        self.store.write("call_end", why=why, **summary)
        log(f"дзвінок завершено: {summary['seconds']:.0f} с, втрати {summary['loss_percent']}%")

    # --- цикл ---

    def _reload_config(self):
        """Підхоплює зміни з вікна налаштувань без перезапуску, щоб не обірвати запис дзвінка."""
        changed = config.modified()
        if changed == self.config_changed:
            return
        self.config_changed = changed
        try:
            fresh = config.load()
        except ValueError as e:
            log(f"{e}; лишаю попередні налаштування")
            return
        if (fresh.address, fresh.name_match) != (self.cfg.address, self.cfg.name_match) and not self.call:
            self.device = None
        started = fresh.autoconnect and not self.cfg.autoconnect
        self.cfg = fresh
        self.policy.max_interval = fresh.max_interval
        if not fresh.autoconnect:
            self.policy.connected()
        elif started and self.device and not self.is_connected:
            self.policy.started(time.monotonic())
        log("налаштування оновлено")

    def _tick(self):
        self._reload_config()
        if not self.device and not self._find_device():
            return True
        now = time.time()
        if self.is_connected and not self.sleeping:
            if self.cfg.make_default and time.monotonic() < self.route_until:
                self._route()
            voice = self._voice_link()
            if voice and not self.call:
                self._start_call()
            elif not voice and self.call:
                self._end_call("ended")
            elif self.call and now - self.call.window_started >= self.cfg.sample_seconds:
                self._sample(now)
        elif self.policy.is_due(time.monotonic()) and not self.connecting:
            if self._paused():
                self.policy.failed(time.monotonic(), busy=True)
            else:
                self._try_connect()
        return True

    def _quit(self):
        self._end_call("service_stop")
        self.store.write("service_stop")
        self.loop.quit()
        return False

    def run(self):
        flags = Gio.DBusSignalFlags.NONE
        self.bus.signal_subscribe(
            BLUEZ, "org.freedesktop.DBus.Properties", "PropertiesChanged",
            None, None, flags, self._on_properties)
        self.bus.signal_subscribe(
            BLUEZ, DEVICE, "Disconnected", None, None, flags, self._on_disconnect_reason)
        self.bus.signal_subscribe(
            "org.freedesktop.login1", "org.freedesktop.login1.Manager", "PrepareForSleep",
            None, None, flags, self._on_sleep)
        for sig in (signal.SIGTERM, signal.SIGINT):
            GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, sig, self._quit)
        self.store.write("service_start", version=__version__)
        if not self._find_device():
            log(f"спарених навушників «{self.cfg.name_match}» не знайдено, чекаю")
        elif self.is_connected:
            self.last_audio = time.time()
        elif self.cfg.autoconnect:
            self.policy.started(time.monotonic())
        GLib.timeout_add_seconds(TICK_S, self._tick)
        self.loop.run()
