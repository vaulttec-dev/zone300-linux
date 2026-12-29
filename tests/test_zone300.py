import re
import struct
import tempfile
import unittest
from pathlib import Path

from zone300 import config, losses, report, system
from zone300.policy import BLUEZ_RETRY_S, ReconnectPolicy
from zone300.store import Store

FIXTURES = Path(__file__).parent / "fixtures"


def load(name):
    """Рядки journalctl -o short-precise → вікно втрат."""
    w = losses.Window()
    for line in (FIXTURES / name).read_text().splitlines():
        h, m, s = re.search(r"(\d\d):(\d\d):(\d\d\.\d+)", line).groups()
        w.feed(int(h) * 3600 + int(m) * 60 + float(s), line)
    return w


class Losses(unittest.TestCase):
    def test_call_with_phone_connected(self):
        w = load("call-phone-on.log")
        self.assertEqual((len(w.losses), w.lost, w.plc, w.decode_errors), (101, 103, 103, 86))
        period, share = losses.rhythm(w.losses)
        self.assertAlmostEqual(period, 498.7, delta=1)
        self.assertGreater(share, 0.8)

    def test_call_with_phone_off(self):
        w = load("call-phone-off.log")
        self.assertEqual(w.lost, 16)
        self.assertIsNone(losses.rhythm(w.losses))

    def test_idle(self):
        w = load("idle-test.log")
        self.assertEqual(w.lost, 8)
        self.assertIsNone(losses.rhythm(w.losses))

    def test_rhythm_survives_counter_wrap(self):
        events = [[0, (65000 + 66 * i) % 65536, 1] for i in range(20)]
        self.assertEqual(losses.rhythm(events), (495.0, 1.0))

    def test_foreign_topics_ignored(self):
        w = losses.Window()
        w.feed(1, "D spa.bluez5.sink.media [x]: 0x0: lost packets:5 (1 -> 6)")
        self.assertEqual(w.lost, 0)

    def test_percent(self):
        self.assertAlmostEqual(losses.loss_percent(103, 45), 1.72, places=2)
        self.assertEqual(losses.loss_percent(3, 0), 0.0)


class Policy(unittest.TestCase):
    def test_leaves_bluez_alone_after_link_loss(self):
        p = ReconnectPolicy()
        p.disconnected("timeout", 0)
        self.assertFalse(p.is_due(BLUEZ_RETRY_S - 1))
        self.assertTrue(p.is_due(BLUEZ_RETRY_S))

    def test_deliberate_disconnect_is_respected(self):
        p = ReconnectPolicy()
        p.disconnected("local", 0)
        self.assertFalse(p.is_due(1e9))

    def test_stalled_link_is_not_deliberate(self):
        p = ReconnectPolicy()
        p.disconnected("stalled", 0)
        self.assertTrue(p.is_due(30))

    def test_backoff_grows_to_limit(self):
        p, now, gaps = ReconnectPolicy(300), 0, []
        p.disconnected("remote", now)
        for _ in range(5):
            gaps.append(p.due - now)
            now = p.due
            p.failed(now)
        self.assertEqual(gaps, [60, 120, 240, 300, 300])

    def test_busy_does_not_grow(self):
        p = ReconnectPolicy()
        p.resumed(0)
        p.failed(10, busy=True)
        self.assertEqual(p.due, 20)

    def test_connected_stops_attempts(self):
        p = ReconnectPolicy()
        p.started(0)
        p.connected()
        self.assertFalse(p.is_due(1e9))


class System(unittest.TestCase):
    def test_parse_links(self):
        info = struct.pack("<H6sBBHI", 4, bytes([6, 5, 4, 3, 2, 0xA1]), 2, 0, 1, 0)
        buf = struct.pack("<HH", 0, 1) + info + bytes(16)
        self.assertEqual(system.parse_links(buf), [("A1:02:03:04:05:06", 2, False)])


    def test_pick_node(self):
        listing = (
            "1\talsa_input.usb\tPipeWire\n"
            "2\tbluez_output.A1:02:03:04:05:06.monitor\tPipeWire\n"
            "3\tbluez_input.FF:02:03:04:05:06\tPipeWire\n"
            "4\tbluez_input.A1_02_03_04_05_06.0\tPipeWire\n"
        )
        found = system.pick_node(listing, "bluez_input", "a1:02:03:04:05:06")
        self.assertEqual(found, "bluez_input.A1_02_03_04_05_06.0")
        self.assertIsNone(system.pick_node(listing, "bluez_output", "A1:02:03:04:05:06"))


class StoreTest(unittest.TestCase):
    def test_rotation_keeps_order_and_limit(self):
        with tempfile.TemporaryDirectory() as d:
            s = Store(Path(d) / "s", max_bytes=400)
            for i in range(200):
                s.write("x", i=i)
            seen = [e["i"] for e in s.read()]
            self.assertEqual(seen, list(range(seen[0], 200)))
            self.assertEqual(len(list(s.dir.glob("*.jsonl"))), 4)

    def test_broken_line_skipped(self):
        with tempfile.TemporaryDirectory() as d:
            s = Store(Path(d))
            s.write("a")
            with s.path.open("a") as f:
                f.write('{"t":1,"eve\n')
            s.write("b")
            self.assertEqual([e["event"] for e in s.read()], ["a", "b"])


class Report(unittest.TestCase):
    def sample(self, start, losses_):
        return {"t": start + 45, "event": "call_sample", "since": start, "losses": losses_}

    def test_marks_split_call(self):
        on, off = load("call-phone-on.log").losses, load("call-phone-off.log").losses
        end = {
            "t": 100, "event": "call_end", "why": "ended", "seconds": 91, "loss_percent": 0.99,
            "rhythm_ms": 498.7, "rhythm_share": 0.6, "mic_min": 59, "rssi_min": -32, "scanning": True,
        }
        events = [
            {"t": 0, "event": "mark", "text": "телефон увімкнено"},
            {"t": 5, "event": "call_start", "mic_before": 53},
            self.sample(5, on),
            {"t": 51, "event": "mark", "text": "телефон вимкнено"},
            self.sample(52, off),
            end,
            {"t": 700, "event": "disconnected", "reason": "remote", "in_call": False, "idle_seconds": 600},
        ]
        (call,) = report.calls(events)
        self.assertEqual([s["label"] for s in call["segments"]], ["телефон увімкнено", "телефон вимкнено"])
        self.assertEqual([report.segment_stats(s)[0] for s in call["segments"]], [103, 16])
        text = report.render(events, 10, 100)
        for part in ("499 мс", "до 59%", "пошук Bluetooth", "10.0 хв без звуку", "[телефон вимкнено]"):
            self.assertIn(part, text)

    def test_unfinished_and_empty(self):
        self.assertIn("ще немає", report.render([], 5, 100))
        text = report.render([{"t": 0, "event": "call_start"}], 5, 100)
        self.assertIn("без завершення", text)


class ConfigTest(unittest.TestCase):
    def load(self, text):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "c.toml"
            path.write_text(text)
            return config.load(path)

    def test_example_matches_defaults(self):
        example = Path(__file__).parent.parent / "config" / "config.toml.example"
        self.assertEqual(config.load(example), config.Config())

    def test_errors(self):
        for bad in ("typo = 1", "mic_level = 150", 'autoconnect = "yes"', "sample_seconds = 1"):
            with self.assertRaises(ValueError, msg=bad):
                self.load(bad)


if __name__ == "__main__":
    unittest.main()
