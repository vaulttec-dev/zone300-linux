//! Черга між навушниками й програмою, що записує: згладжує нерівний прихід пакетів і різницю годинників.

use std::collections::VecDeque;

/// Запас, з якого починаємо віддавати звук: 30 мс понад одну порцію.
const RESERVE: usize = 1440;
/// Більше цього — програма спала, старе вже нікому не потрібне.
const TOO_MUCH: usize = 14_400;
/// Найбільша зміна швидкості. На слух 0,3% непомітно, а різницю годинників покриває з запасом.
const MAX_DRIFT: f64 = 0.003;

#[derive(Default)]
pub struct Ring {
    samples: VecDeque<f32>,
    /// Де ми між першим і другим відліком черги.
    position: f64,
    flowing: bool,
    /// Скільки разів звук закінчився посеред запису.
    pub underruns: u32,
}

/// Гладка крива через чотири сусідні відліки (Catmull–Rom).
fn between([a, b, c, d]: [f32; 4], t: f32) -> f32 {
    let slope = c - a;
    b + 0.5 * t * (slope + t * (2.0 * a - 5.0 * b + 4.0 * c - d + t * (3.0 * (b - c) + d - a)))
}

impl Ring {
    pub fn push(&mut self, block: &[f32]) {
        self.samples.extend(block);
    }

    pub fn clear(&mut self) {
        *self = Self { underruns: self.underruns, ..Self::default() };
    }

    pub fn pull(&mut self, count: usize, mut put: impl FnMut(usize, f32)) {
        let target = count + RESERVE;
        if self.samples.len() > TOO_MUCH + target {
            self.samples.drain(..self.samples.len() - target);
        }
        self.flowing |= self.samples.len() >= target;
        let excess = (self.samples.len() as f64 - target as f64) / target as f64;
        let step = 1.0 + (excess * 0.01).clamp(-MAX_DRIFT, MAX_DRIFT);
        for i in 0..count {
            let near = |n: usize| self.samples.get(n).copied();
            let sample = match (near(0), near(1), near(2), near(3)) {
                (Some(a), Some(b), Some(c), Some(d)) if self.flowing => {
                    between([a, b, c, d], self.position as f32)
                }
                _ => {
                    self.underruns += u32::from(self.flowing);
                    self.flowing = false; // спершу знову наберемо запас
                    0.0
                }
            };
            put(i, sample);
            if self.flowing {
                self.position += step;
                while self.position >= 1.0 {
                    self.samples.pop_front();
                    self.position -= 1.0;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pull(ring: &mut Ring, count: usize) -> Vec<f32> {
        let mut out = vec![0.0; count];
        ring.pull(count, |i, x| out[i] = x);
        out
    }

    #[test]
    fn waits_for_reserve_then_flows() {
        let mut ring = Ring::default();
        ring.push(&[0.5; 1000]);
        assert_eq!(pull(&mut ring, 480), [0.0; 480]);
        ring.push(&[0.5; 1000]);
        assert!(pull(&mut ring, 480).iter().all(|x| (x - 0.5).abs() < 1e-6));
    }

    /// Навушники на 0,1% швидші або повільніші за комп'ютер: за 5 хвилин черга не росте й не порожніє.
    #[test]
    fn follows_clock_difference() {
        for drift in [-0.001, 0.0, 0.001] {
            let (mut ring, mut phase, mut owed) = (Ring::default(), 0.0f32, 0.0f64);
            let mut previous = 0.0;
            for tick in 0..30_000 {
                owed += 480.0 * (1.0 + drift);
                let block: Vec<f32> = (0..owed as usize)
                    .map(|_| {
                        phase = (phase + 0.05) % std::f32::consts::TAU;
                        phase.sin()
                    })
                    .collect();
                owed -= block.len() as f64;
                ring.push(&block);
                let out = pull(&mut ring, 480);
                if tick > 10 {
                    let jump =
                        out.iter().fold((0f32, previous), |(max, old), x| (max.max((x - old).abs()), *x)).0;
                    assert!(jump < 0.06, "клацання {jump} на {tick}, різниця {drift}");
                }
                previous = out[479];
            }
            assert!((1000..3500).contains(&ring.samples.len()), "{} при {drift}", ring.samples.len());
        }
    }

    #[test]
    fn counts_underruns_once() {
        let mut ring = Ring::default();
        pull(&mut ring, 480);
        assert_eq!(ring.underruns, 0, "ще нічого не прийшло");
        ring.push(&[0.5; 2000]);
        (0..10).for_each(|_| drop(pull(&mut ring, 480)));
        ring.clear();
        assert_eq!(ring.underruns, 1);
    }

    #[test]
    fn drops_stale_sound() {
        let mut ring = Ring::default();
        ring.push(&vec![0.1; 48_000]);
        pull(&mut ring, 480);
        assert!(ring.samples.len() <= RESERVE + 2);
    }
}
