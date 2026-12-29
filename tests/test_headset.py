import tempfile
import unittest
from pathlib import Path
from unittest import mock

from zone300 import centurion, config, headset
from zone300.centurion import ProtocolError

INDEX = {0x0001: 1, 0x0100: 2, 0x0104: 4, 0x0108: 5, 0x0201: 7, 0x0500: 9, 0x0501: 10, 0x0502: 11}


class FakeHeadset:
    """Відповідає на кадри так, як описано в docs/protocol.md; ріже відповіді на шматки."""

    def __init__(self):
        self.memory = {
            (0x0108, 0): b"\x1e", (0x0201, 0): bytes([3, 0, 0, 127, 0, 0x81]), (0x0500, 2): b"\x05",
            (0x0502, 2): b"\x01", (0x0104, 0): bytes([80, 80, 0]), (0x0501, 0): b"\x02",
        }
        self.setters = {(0x0108, 1): 0, (0x0201, 1): 0, (0x0500, 3): 2, (0x0502, 3): 2}
        self.writes = []
        self.ignore_writes = False
        self.out = b""
        self.noise = b""

    def sendall(self, frame):
        (message,), rest = centurion.unpack(frame)
        assert rest == b""
        index, call, params = message[1], message[2], message[3:]
        function = call >> 4
        if index == 0 and function == 1:
            reply = bytes([1, 32, params[0]])
        elif index == 0:
            reply = bytes([INDEX.get(int.from_bytes(params, "big"), 0), 0, 1])
        else:
            feature = {v: k for k, v in INDEX.items()}[index]
            if (feature, function) in self.setters:
                self.writes.append((feature, function, params))
                if not self.ignore_writes:
                    self.memory[feature, self.setters[feature, function]] = params
                reply = b""
            elif (feature, function) in self.memory:
                reply = self.memory[feature, function]
            else:
                self.out += self.noise + centurion.pack(bytes([0, 0xFF, index, call, 2]))
                return
        self.out += self.noise + centurion.pack(bytes([0, index, call]) + reply)

    def recv(self, _size):
        if not self.out:
            raise TimeoutError
        chunk, self.out = self.out[:3], self.out[3:]
        return chunk

    def settimeout(self, _value):
        pass

    def connect(self, _address):
        pass

    def close(self):
        pass


def open_headset(fake, backup=None, busy=False):
    with mock.patch.object(centurion.socket, "socket", return_value=fake):
        return headset.Headset("AA:BB:CC:DD:EE:FF", backup, busy=lambda _a: busy)


class Frames(unittest.TestCase):
    def test_crc_matches_known_value(self):
        # CRC-16/MCRF4XX: 0x8408, початок 0xFFFF, без інверсії наприкінці
        self.assertEqual(centurion.crc16(b"123456789"), 0x6F91)

    def test_round_trip_and_split(self):
        first, second = centurion.pack(b"\0\1\2abc"), centurion.pack(bytes(300))
        messages, rest = centurion.unpack(first + second[:10])
        self.assertEqual(messages, [b"\0\1\2abc"])
        self.assertEqual(centurion.unpack(rest + second[10:]), ([bytes(300)], b""))

    def test_damaged_frame_is_skipped(self):
        bad = bytearray(centurion.pack(b"\0\1\2abc"))
        bad[4] ^= 1
        good = centurion.pack(b"\0\1\2ok")
        self.assertEqual(centurion.unpack(b"\x13\x99" + bytes(bad) + good)[0], [b"\0\1\2ok"])


class Settings(unittest.TestCase):
    def test_reads_everything_supported(self):
        fake = FakeHeadset()
        fake.noise = centurion.pack(bytes([0, 5, 0x00, 60]))  # подія посеред відповіді
        with open_headset(fake) as h:
            self.assertEqual(h.read(), {
                "sleep": 30, "sidetone": 5, "voice": True, "equalizer": [0, 0, 100, 0, -100],
                "battery": 80, "hosts": 2,
            })
        self.assertEqual(fake.writes, [])

    def test_write_sends_all_params_and_keeps_preset(self):
        fake = FakeHeadset()
        with open_headset(fake) as h:
            self.assertEqual(h.write("sleep", 60), 60)
            self.assertEqual(h.write("equalizer", [100, 0, 0, 0, -50]), [100, 0, 0, 0, -50])
            self.assertEqual(h.write("sleep", 60), 60)  # те саме значення вдруге не пишемо
        self.assertEqual(fake.writes, [
            (0x0108, 1, b"\x3c"), (0x0201, 1, bytes([3, 127, 0, 0, 0, 0xC0])),
        ])

    def test_unaccepted_value_is_an_error(self):
        fake = FakeHeadset()
        fake.ignore_writes = True
        with open_headset(fake) as h, self.assertRaises(ProtocolError):
            h.write("sleep", 60)

    def test_unknown_reply_format_is_not_written(self):
        fake = FakeHeadset()
        fake.memory[0x0108, 0] = bytes(6)
        with open_headset(fake) as h, self.assertRaises(ProtocolError):
            h.write("sleep", 60)
        self.assertEqual(fake.writes, [])

    def test_unsupported_feature(self):
        with open_headset(FakeHeadset()) as h, self.assertRaises(ProtocolError):
            h.write("rotate_mute", True)

    def test_wrong_values(self):
        with open_headset(FakeHeadset()) as h:
            for name, value in (("sleep", 7), ("sidetone", 11), ("equalizer", [0] * 4), ("equalizer", [101] * 5)):
                with self.subTest(name=name), self.assertRaises(ValueError):
                    h.write(name, value)

    def test_dangerous_calls_are_refused(self):
        fake = FakeHeadset()
        with open_headset(fake) as h:
            # скидання до заводських, перейменування, очищення списку пристроїв, оновлення прошивки
            for call in ((0x0100, 4), (0x0502, 4), (0x0502, 12), (0x0101, 1), (0x0501, 11), (0x010A, 0), (0x00D1, 1)):
                with self.subTest(call=call), self.assertRaises(PermissionError):
                    h.call(*call, b"\1")
            with self.assertRaises(PermissionError):
                h.call(0x0201, 1)  # запис без параметрів
        self.assertEqual(fake.writes, [])

    def test_nothing_is_opened_during_a_call(self):
        with self.assertRaises(headset.Busy):
            open_headset(FakeHeadset(), busy=True)

    def test_backup_keeps_first_values(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "backup.json"
            with open_headset(FakeHeadset(), path) as h:
                h.write("sleep", 60)
                h.read()
            self.assertIn('"sleep": "1e"', path.read_text())


class SavingConfig(unittest.TestCase):
    def test_changes_only_named_values(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "config.toml"
            path.write_text("# моє\nautoconnect = true  # вдома\nmic_level = 90\n")
            config.save(path, autoconnect=False, make_default=False)
            self.assertEqual(
                path.read_text(),
                "# моє\nautoconnect = false  # вдома\nmic_level = 90\nmake_default = false\n")
            self.assertEqual(config.load(path).mic_level, 90)

    def test_creates_file_and_refuses_bad_value(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "zone300" / "config.toml"
            config.save(path, mic_level=80)
            with self.assertRaises(ValueError):
                config.save(path, mic_level=180)
            self.assertEqual(config.load(path).mic_level, 80)
            self.assertEqual([p.name for p in path.parent.iterdir()], ["config.toml"])
