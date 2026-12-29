//! Розбір діагностики `PipeWire` про голосовий канал і статистика втрат.
//!
//! `PipeWire` нумерує голосові пакети mSBC (один на 7,5 мс) і пише в журнал кожен пропуск:
//!     ... `decode_data`]: 0x...: lost packets:1 (51720 -> 51721)
//! Сам звук сюди не потрапляє.

use std::collections::HashMap;

pub const PACKET_S: f64 = 0.0075;
/// Перша секунда з'єднання завжди з помилками, це не втрати.
pub const STARTUP_S: f64 = 1.0;

/// (час, номер пакета, скільки втрачено)
pub type Loss = (f64, u16, u32);

/// Лічильники за проміжок часу.
#[derive(Clone, Debug, Default)]
pub struct Window {
    pub losses: Vec<Loss>,
    /// Пакети, які `PipeWire` домалював замість втрачених.
    pub plc: u32,
    pub decode_errors: u32,
    pub underruns: u32,
}

impl Window {
    pub fn lost(&self) -> u32 {
        lost(&self.losses)
    }

    pub fn feed(&mut self, ts: f64, message: &str) {
        if !message.contains("spa.bluez5.source.media") {
            return;
        }
        if let Some((count, seq)) = parse_lost(message) {
            self.losses.push((round(ts, 3), seq, count));
        } else if message.contains("produced PLC audio") {
            self.plc += 1;
        } else if message.contains("failed to decode data") {
            self.decode_errors += 1;
        } else if message.contains("underrun") {
            self.underruns += 1;
        }
    }
}

/// «lost packets:1 (51720 -> 51721)» → (1, 51720)
fn parse_lost(message: &str) -> Option<(u32, u16)> {
    let (_, rest) = message.split_once("lost packets:")?;
    let (count, rest) = rest.split_once(" (")?;
    let (seq, _) = rest.split_once(" -> ")?;
    Some((count.parse().ok()?, seq.parse().ok()?))
}

pub fn round(value: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    (value * scale).round() / scale
}

pub fn lost(losses: &[Loss]) -> u32 {
    losses.iter().map(|(_, _, n)| n).sum()
}

pub fn loss_percent(lost: u32, seconds: f64) -> f64 {
    if seconds > 0.0 { 100.0 * f64::from(lost) * PACKET_S / seconds } else { 0.0 }
}

/// Чи губляться пакети з однаковим кроком: (період у мс, частка проміжків із цим кроком).
///
/// Радіозавади дають випадкові проміжки; сталий крок означає, що канал регулярно забирає щось інше.
pub fn rhythm(losses: &[Loss]) -> Option<(f64, f64)> {
    const MIN_EVENTS: usize = 10;
    const MIN_SHARE: f64 = 0.4;
    // Менші проміжки — це одна серія завад, а не ритм.
    const MIN_GAP: u16 = 10;

    if losses.len() < MIN_EVENTS {
        return None;
    }
    let gaps: Vec<u16> = losses.windows(2).map(|w| w[1].1.wrapping_sub(w[0].1)).collect();
    let mut counts: HashMap<u16, u32> = HashMap::new();
    for &gap in gaps.iter().filter(|g| **g >= MIN_GAP) {
        *counts.entry(gap).or_default() += 1;
    }
    let count = |gap: u16| counts.get(&gap).copied().unwrap_or(0);
    let around = |gap: u16| [gap - 1, gap, gap.saturating_add(1)];
    let near = |gap: u16| around(gap).into_iter().map(count).sum::<u32>();

    let best = *counts.keys().max_by_key(|g| (near(**g), count(**g), std::cmp::Reverse(**g)))?;
    let share = f64::from(near(best)) / gaps.len() as f64;
    if share < MIN_SHARE {
        return None;
    }
    let total: u32 = around(best).into_iter().map(|g| u32::from(g) * count(g)).sum();
    let mean = f64::from(total) / f64::from(near(best));
    Some((round(mean * PACKET_S * 1000.0, 1), round(share, 2)))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Рядки `journalctl -o short-precise` → вікно втрат.
    pub fn load(name: &str) -> Window {
        let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        let mut window = Window::default();
        for line in std::fs::read_to_string(path).unwrap().lines() {
            let clock = line.split(' ').find(|w| w.matches(':').count() == 2).unwrap();
            let ts = clock.split(':').fold(0.0, |sum, part| sum * 60.0 + part.parse::<f64>().unwrap());
            window.feed(ts, line);
        }
        window
    }

    #[test]
    fn call_with_phone_connected() {
        let w = load("call-phone-on.log");
        assert_eq!((w.losses.len(), w.lost(), w.plc, w.decode_errors), (101, 103, 103, 86));
        let (period, share) = rhythm(&w.losses).unwrap();
        assert!((period - 498.7).abs() < 1.0 && share > 0.8, "{period} {share}");
    }

    #[test]
    fn no_rhythm_without_phone_or_call() {
        for (name, lost) in [("call-phone-off.log", 16), ("idle-test.log", 8)] {
            let w = load(name);
            assert_eq!((w.lost(), rhythm(&w.losses)), (lost, None), "{name}");
        }
    }

    #[test]
    fn rhythm_survives_counter_wrap() {
        let losses: Vec<Loss> = (0..20).map(|i| (0.0, 65000u16.wrapping_add(66 * i), 1)).collect();
        assert_eq!(rhythm(&losses), Some((495.0, 1.0)));
    }

    #[test]
    fn foreign_topics_ignored() {
        let mut w = Window::default();
        w.feed(1.0, "D spa.bluez5.sink.media [x]: 0x0: lost packets:5 (1 -> 6)");
        assert_eq!(w.lost(), 0);
    }

    #[test]
    fn percent() {
        assert_eq!(round(loss_percent(103, 45.0), 2), 1.72);
        assert_eq!(loss_percent(3, 0.0), 0.0);
    }
}
