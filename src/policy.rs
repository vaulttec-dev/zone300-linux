//! Коли пробувати підключити навушники. Лише рішення, без Bluetooth, щоб це можна було тестувати.

use std::time::{Duration, Instant};

/// Після обриву зв'язку `BlueZ` сам робить 7 спроб приблизно за 3 хвилини; не заважаємо йому.
const AFTER_LINK_LOSS: Duration = Duration::from_secs(200);
/// Навушники вимкнулися або заснули; увімкнуться — зазвичай прийдуть самі.
const AFTER_REMOTE: Duration = Duration::from_secs(60);
/// Канал завис і ядро його закрило.
const AFTER_STALL: Duration = Duration::from_secs(30);
/// Служба стартувала або комп'ютер прокинувся; `BlueZ` робить одну спробу на 2-й секунді.
const AFTER_START: Duration = Duration::from_secs(10);
const MIN_BACKOFF: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub struct ReconnectPolicy {
    pub max_interval: Duration,
    /// Коли наступна спроба; `None` — не пробувати.
    due: Option<Instant>,
    delay: Option<Duration>,
}

impl ReconnectPolicy {
    pub fn new(max_interval: Duration) -> Self {
        Self { max_interval, due: None, delay: None }
    }

    /// `reason` — остання частина `org.bluez.Reason.*`, малими літерами.
    pub fn disconnected(&mut self, reason: &str, now: Instant) {
        match reason {
            // від'єднали з комп'ютера навмисно або він засинає
            "local" | "suspend" => self.stop(),
            "timeout" => self.schedule(AFTER_LINK_LOSS, now),
            "stalled" => self.schedule(AFTER_STALL, now),
            _ => self.schedule(AFTER_REMOTE, now),
        }
    }

    pub fn started(&mut self, now: Instant) {
        self.schedule(AFTER_START, now);
    }

    pub fn stop(&mut self) {
        (self.due, self.delay) = (None, None);
    }

    pub fn failed(&mut self, now: Instant) {
        let delay = self.delay.unwrap_or(AFTER_START).max(MIN_BACKOFF) * 2;
        self.schedule(delay, now);
    }

    /// `BlueZ` уже підключається сам або звук ще не готовий: це не невдача, паузу не збільшуємо.
    pub fn postpone(&mut self, now: Instant) {
        self.schedule(self.delay.unwrap_or(AFTER_START), now);
    }

    pub fn is_due(&self, now: Instant) -> bool {
        self.due.is_some_and(|due| now >= due)
    }

    fn schedule(&mut self, delay: Duration, now: Instant) {
        let delay = delay.min(self.max_interval);
        (self.due, self.delay) = (Some(now + delay), Some(delay));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> (ReconnectPolicy, Instant) {
        (ReconnectPolicy::new(Duration::from_secs(300)), Instant::now())
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn leaves_bluez_alone_after_link_loss() {
        let (mut p, now) = policy();
        p.disconnected("timeout", now);
        assert!(!p.is_due(now + secs(199)));
        assert!(p.is_due(now + secs(200)));
    }

    #[test]
    fn deliberate_disconnect_is_respected() {
        let (mut p, now) = policy();
        p.started(now);
        p.disconnected("local", now);
        assert!(!p.is_due(now + secs(1_000_000)));
    }

    #[test]
    fn stalled_link_is_not_deliberate() {
        let (mut p, now) = policy();
        p.disconnected("stalled", now);
        assert!(p.is_due(now + secs(30)));
    }

    #[test]
    fn backoff_grows_to_limit() {
        let (mut p, mut now) = policy();
        p.disconnected("remote", now);
        let mut gaps = vec![];
        for _ in 0..5 {
            gaps.push((p.due.unwrap() - now).as_secs());
            now = p.due.unwrap();
            p.failed(now);
        }
        assert_eq!(gaps, [60, 120, 240, 300, 300]);
    }

    #[test]
    fn postponing_does_not_grow() {
        let (mut p, now) = policy();
        p.started(now);
        p.postpone(now + secs(10));
        assert_eq!(p.due, Some(now + secs(20)));
    }

    #[test]
    fn stop_cancels_attempts() {
        let (mut p, now) = policy();
        p.started(now);
        p.stop();
        assert!(!p.is_due(now + secs(1_000_000)));
    }
}
