"""Вікно налаштувань: самі навушники, поведінка на цьому комп'ютері, якість останніх дзвінків."""

import subprocess
import threading
import time

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Handy", "1")
from gi.repository import Gio, GLib, GObject, Gtk, Handy

from . import __version__, bluez, config, headset
from .centurion import ProtocolError
from .store import Store

APP_ID = "dev.vaulttec.zone300"
POLL_S = 3
SETTLE_MS = 600  # скільки чекати після останнього руху повзунка, перш ніж записати
BAND_NAMES = ("Низькі", "Нижні середні", "Середні", "Верхні середні", "Високі")


def sleep_label(minutes):
    if minutes == 0:
        return "ніколи"
    if minutes < 60:
        return f"{minutes} хв"
    return f"{minutes // 60} год" + (f" {minutes % 60} хв" if minutes % 60 else "")


def keep_page_scrolling(widget):
    """Колесо миші над повзунком гортає сторінку, а не змінює налаштування."""
    widget.connect("scroll-event", lambda w, _e: GObject.signal_stop_emission_by_name(w, "scroll-event"))


def call_label(record):
    when = time.strftime("%d.%m %H:%M", time.localtime(record["t"]))
    length = max(1, round(record.get("seconds", 0) / 60))
    return f"{when}, {length} хв", f"втрачено {record.get('loss_percent', 0):g}% голосу".replace(".", ",")


class Window(Handy.ApplicationWindow):
    def __init__(self, app):
        super().__init__(application=app, title="Zone 300", default_width=560, default_height=780)
        self.address = None
        self.state = None  # "ready", "call", "away"
        self.values = {}
        self.busy = False
        self.pending = {}  # назва → значення, яке ще не записано
        self.timers = {}
        self.filling = True  # поки вікно складається, зміни віджетів — не дії людини

        self.refresh = Gtk.Button.new_from_icon_name("view-refresh-symbolic", Gtk.IconSize.BUTTON)
        self.refresh.set_tooltip_text("Прочитати налаштування знову")
        self.refresh.connect("clicked", lambda _b: self._read())
        self.spinner = Gtk.Spinner()
        header = Handy.HeaderBar(title="Zone 300", show_close_button=True)
        header.pack_start(self.refresh)
        header.pack_start(self.spinner)

        self.error = Gtk.Label(wrap=True, xalign=0)
        self.info = Gtk.InfoBar(message_type=Gtk.MessageType.WARNING, show_close_button=True, revealed=False)
        self.info.get_content_area().add(self.error)
        self.info.connect("response", lambda bar, _r: bar.set_revealed(False))

        page = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=24, margin=18)
        page.add(self._status_group())
        page.add(self._headset_group())
        page.add(self._equalizer_group())
        page.add(self._computer_group())
        page.add(self._calls_group())
        clamp = Handy.Clamp(maximum_size=640)
        clamp.add(page)
        scroll = Gtk.ScrolledWindow(hscrollbar_policy=Gtk.PolicyType.NEVER, vexpand=True)
        scroll.add(clamp)
        root = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        for child in (header, self.info, scroll):
            root.add(child)
        self.add(root)
        self.filling = False

        self._poll()
        self.poll = GLib.timeout_add_seconds(POLL_S, self._poll)
        self.connect("destroy", lambda _w: GLib.source_remove(self.poll))

    # --- побудова ---

    @staticmethod
    def _row(title, subtitle=None, widget=None):
        row = Handy.ActionRow(title=title, subtitle=subtitle, activatable=False, selectable=False)
        if widget:
            widget.set_valign(Gtk.Align.CENTER)
            keep_page_scrolling(widget)
            row.add(widget)
            if isinstance(widget, Gtk.Switch):
                row.set_activatable_widget(widget)
        return row

    def _status_group(self):
        group = Handy.PreferencesGroup()
        self.status = self._row("Шукаю навушники…")
        self.battery = Gtk.Label()
        self.status.add(self.battery)
        group.add(self.status)
        return group

    def _switch(self, name):
        widget = Gtk.Switch()
        widget.connect("notify::active", lambda w, _p: self._changed(name, w.get_active(), 0))
        return widget

    def _headset_group(self):
        group = Handy.PreferencesGroup(
            title="Навушники", description="Зберігаються в самих навушниках і діють на будь-якому пристрої.")
        self.sleep = Gtk.ComboBoxText()
        self.sleep.connect("changed", self._sleep_changed)
        self.sidetone = Gtk.Scale.new_with_range(Gtk.Orientation.HORIZONTAL, 0, 10, 1)
        self.sidetone.set_size_request(180, -1)
        self.sidetone.set_value_pos(Gtk.PositionType.RIGHT)
        self.sidetone.connect(
            "value-changed", lambda w: self._changed("sidetone", int(w.get_value()), SETTLE_MS))
        self.voice, self.rotate = self._switch("voice"), self._switch("rotate_mute")
        self.rows = {
            "sleep": self._row("Вимикатися без звуку через", None, self.sleep),
            "sidetone": self._row("Чути власний голос", "0 — не чути себе в навушниках", self.sidetone),
            "voice": self._row("Голосові підказки", "«Підключено», «Мікрофон вимкнено» тощо", self.voice),
            "rotate_mute": self._row(
                "Вимикати мікрофон поворотом", "Піднятий мікрофон не чує", self.rotate),
        }
        for row in self.rows.values():
            group.add(row)
        self.headset_group = group
        return group

    def _equalizer_group(self):
        group = Handy.PreferencesGroup(title="Еквалайзер")
        box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, homogeneous=True, margin=12)
        self.bands = []
        for name in BAND_NAMES:
            scale = Gtk.Scale.new_with_range(Gtk.Orientation.VERTICAL, -100, 100, 5)
            scale.set_inverted(True)
            scale.set_value(0)
            keep_page_scrolling(scale)
            scale.set_size_request(-1, 150)
            scale.add_mark(0, Gtk.PositionType.LEFT, None)
            scale.set_value_pos(Gtk.PositionType.BOTTOM)
            scale.connect("value-changed", lambda _w: self._bands_changed())
            column = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
            column.add(scale)
            column.add(Gtk.Label(label=name, wrap=True, justify=Gtk.Justification.CENTER))
            box.add(column)
            self.bands.append(scale)
        group.add(box)
        flat = Gtk.Button(label="Вирівняти")
        flat.connect("clicked", lambda _b: [s.set_value(0) for s in self.bands])
        group.add(self._row("Без змін звуку", "Усі смуги на нулі", flat))
        self.rows["equalizer"] = group
        return group

    def _computer_group(self):
        group = Handy.PreferencesGroup(
            title="Цей комп'ютер", description="Зберігаються на комп'ютері, діють одразу.")
        try:
            cfg = config.load()
        except ValueError as e:
            self._show_error(str(e))
            cfg = config.Config()
        for key, title, subtitle in (
            ("autoconnect", "Підключати автоматично", "Коли навушники ввімкнено поруч"),
            ("make_default", "Перемикати звук на навушники", "Щойно вони підключаться"),
        ):
            switch = Gtk.Switch(active=getattr(cfg, key))
            switch.connect("notify::active", lambda w, _p, k=key: self._save_config(k, w.get_active()))
            group.add(self._row(title, subtitle, switch))
        mic = Gtk.SpinButton.new_with_range(0, 100, 5)
        mic.set_value(cfg.mic_level)
        mic.connect("value-changed", lambda w: self._save_config("mic_level", w.get_value_as_int()))
        group.add(self._row("Гучність мікрофона на початку дзвінка, %", "0 — не змінювати", mic))
        return group

    def _calls_group(self):
        group = Handy.PreferencesGroup(title="Останні дзвінки")
        try:
            records = list(Store(config.state_dir()).read())
        except OSError:
            records = []
        calls = [r for r in records if r["event"] == "call_end" and r.get("seconds", 0) >= 20][-3:]
        for record in reversed(calls):
            group.add(self._row(*call_label(record)))
        if not calls:
            group.add(self._row("Записів ще немає"))
        return group

    # --- стан ---

    def _poll(self):
        _, dev = bluez.find(config.Config() if not config.modified() else self._config())
        self.address = dev.get("Address")
        try:
            call = bool(dev.get("Connected")) and headset.in_call(self.address)
        except OSError:
            call = False
        state = "call" if call else "ready" if dev.get("Connected") else "away"
        if state != self.state:
            self.state = state
            title, subtitle = {
                "ready": ("Підключено", "Читаю налаштування…"),
                "call": ("Триває дзвінок", "Налаштування навушників відкриються після нього"),
                "away": ("Не підключено", "Увімкніть навушники поруч із комп'ютером"),
            }[state]
            self.status.set_title(title)
            self.status.set_subtitle(subtitle)
            self._sensitive()
            if state == "ready":
                self._read()
        return True

    @staticmethod
    def _config():
        try:
            return config.load()
        except ValueError:
            return config.Config()

    def _sensitive(self):
        ready = self.state == "ready"
        self.refresh.set_sensitive(ready and not self.busy)
        for name, row in self.rows.items():
            row.set_sensitive(ready and name in self.values)

    def _show_error(self, text):
        if hasattr(self, "error"):
            self.error.set_text(text)
            self.info.set_revealed(True)

    # --- обмін із навушниками, завжди в окремому потоці ---

    def _run(self, work, done):
        self.busy = True
        self.spinner.start()
        self._sensitive()
        address, backup = self.address, config.state_dir() / "headset-backup.json"

        def thread():
            try:
                with headset.Headset(address, backup) as h:
                    result, error = work(h), None
            except headset.Busy as e:
                result, error = None, str(e)
            except (ProtocolError, ValueError) as e:
                result, error = None, f"Не вийшло: {e}."
            except OSError as e:
                result, error = None, f"Навушники не відкрили канал налаштувань: {e.strerror or e}."
            GLib.idle_add(finish, result, error)

        def finish(result, error):
            self.busy = False
            self.spinner.stop()
            if error:
                self._show_error(error)
            done(result)
            self._sensitive()
            if self.pending and not error:
                self._flush()
            return False

        threading.Thread(target=thread, daemon=True).start()

    def _read(self):
        if self.busy or self.state != "ready":
            return
        self._run(lambda h: h.read(), self._fill)

    def _fill(self, values):
        if values is None:
            self.status.set_subtitle("Налаштування не прочитано")
            return
        self.values.update(values)
        self.filling = True
        if "sleep" in values:
            choices = sorted({*headset.SLEEP_CHOICES, values["sleep"]}, key=lambda m: m or 1000)
            self.sleep.remove_all()
            for minutes in choices:
                self.sleep.append(str(minutes), sleep_label(minutes))
            self.sleep.set_active_id(str(values["sleep"]))
        if "sidetone" in values:
            self.sidetone.set_value(values["sidetone"])
        if "voice" in values:
            self.voice.set_active(values["voice"])
        if "rotate_mute" in values:
            self.rotate.set_active(values["rotate_mute"])
        for scale, value in zip(self.bands, values.get("equalizer", ())):
            scale.set_value(value)
        self.filling = False
        if "battery" in self.values:
            self.battery.set_text(f"заряд {self.values['battery']}%")
        hosts = self.values.get("hosts")
        if hosts is not None:
            self.status.set_subtitle(
                "Лише до цього комп'ютера" if hosts == 1 else f"Одночасно до пристроїв: {hosts}")
        elif self.state == "ready":
            self.status.set_subtitle("")

    def _sleep_changed(self, combo):
        if combo.get_active_id() is not None:
            self._changed("sleep", int(combo.get_active_id()), 0)

    def _bands_changed(self):
        self._changed("equalizer", [round(s.get_value()) for s in self.bands], SETTLE_MS)

    def _changed(self, name, value, delay):
        if self.filling:
            return
        self.pending[name] = value
        if name in self.timers:
            GLib.source_remove(self.timers.pop(name))
        self.timers[name] = GLib.timeout_add(delay, self._settled, name)

    def _settled(self, name):
        self.timers.pop(name, None)
        if not self.busy:
            self._flush()
        return False

    def _flush(self):
        ready = {n: v for n, v in self.pending.items() if n not in self.timers}
        if not ready:
            return
        for name in ready:
            del self.pending[name]

        def written(values):
            # Не вдалося — повертаємо у вікно те, що справді стоїть у навушниках.
            self._fill(values if values is not None else {n: v for n, v in self.values.items() if n in ready})

        self._run(lambda h: {n: h.write(n, v) for n, v in ready.items()}, written)

    def _save_config(self, key, value):
        try:
            config.save(**{key: value})
        except (OSError, ValueError) as e:
            self._show_error(str(e))


def service_missing():
    cmd = ["systemctl", "--user", "is-active", "--quiet", "zone300"]
    return subprocess.run(cmd, check=False).returncode != 0


class App(Gtk.Application):
    def __init__(self):
        super().__init__(application_id=APP_ID, flags=Gio.ApplicationFlags.FLAGS_NONE)

    def do_startup(self):
        Gtk.Application.do_startup(self)
        Handy.init()

    def do_activate(self):
        window = self.get_active_window()
        if not window:
            window = Window(self)
            window.show_all()
            if service_missing():
                window._show_error("Служба zone300 не працює: навушники не підключатимуться самі.")
        window.present()


def main():
    GLib.set_prgname(APP_ID)
    GLib.set_application_name(f"Zone 300 {__version__}")
    return App().run([])
