"""Коли пробувати підключити навушники. Лише рішення, без Bluetooth, щоб це можна було тестувати."""

# Після обриву зв'язку BlueZ сам робить 7 спроб приблизно за 3 хвилини; не заважаємо йому.
BLUEZ_RETRY_S = 200
FIRST_DELAY = {
    "timeout": BLUEZ_RETRY_S,  # зв'язок обірвався
    "remote": 60,  # навушники вимкнулися або заснули; увімкнуться — зазвичай прийдуть самі
    "stalled": 30,  # канал завис і ядро його закрило
    "resume": 10,  # комп'ютер прокинувся; BlueZ робить одну спробу на 2-й секунді
    "start": 10,
}


class ReconnectPolicy:
    def __init__(self, max_interval=300):
        self.max_interval = max_interval
        self.due = None  # коли наступна спроба; None — не пробувати
        self._delay = None

    def disconnected(self, reason, now):
        """reason — остання частина org.bluez.Reason.*, малими літерами."""
        if reason == "local":
            self.due = self._delay = None  # від'єднали з комп'ютера навмисно
        elif reason == "suspend":
            self.due = self._delay = None  # продовжимо після пробудження
        else:
            self._schedule(FIRST_DELAY.get(reason, FIRST_DELAY["remote"]), now)

    def started(self, now):
        self._schedule(FIRST_DELAY["start"], now)

    def resumed(self, now):
        self._schedule(FIRST_DELAY["resume"], now)

    def connected(self):
        self.due = self._delay = None

    def failed(self, now, busy=False):
        """busy: BlueZ уже підключається сам — це не невдача, паузу не збільшуємо."""
        delay = self._delay or FIRST_DELAY["start"]
        self._schedule(delay if busy else min(max(delay, 15) * 2, self.max_interval), now)

    def is_due(self, now):
        return self.due is not None and now >= self.due

    def _schedule(self, delay, now):
        self._delay = min(delay, self.max_interval)
        self.due = now + self._delay
