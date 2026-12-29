"""Пошук навушників у BlueZ."""

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

BLUEZ = "org.bluez"
DEVICE = "org.bluez.Device1"


def objects(bus):
    """Усі об'єкти BlueZ. GLib.Error, якщо він не відповідає."""
    reply = bus.call_sync(
        BLUEZ, "/", "org.freedesktop.DBus.ObjectManager", "GetManagedObjects",
        None, None, Gio.DBusCallFlags.NONE, 5000,
    )
    return reply.unpack()[0]


def pick(found, cfg):
    """(шлях, властивості) спарених навушників або (None, {})."""
    wanted = cfg.address.upper()
    for path, ifaces in found.items():
        dev = ifaces.get(DEVICE)
        if not dev or not dev.get("Paired"):
            continue
        if dev["Address"].upper() == wanted if wanted else cfg.name_match in dev.get("Name", ""):
            return path, dev
    return None, {}


def find(cfg):
    try:
        return pick(objects(Gio.bus_get_sync(Gio.BusType.SYSTEM)), cfg)
    except GLib.Error:
        return None, {}
