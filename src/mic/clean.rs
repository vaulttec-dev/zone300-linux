//! Обробка голосу: перехід на 48 кГц і шумоподавлення `DeepFilterNet`.

use std::collections::VecDeque;

use df::tract::{DfParams, DfTract, RuntimeParams};
use ndarray::{Array2, ArrayView2};

pub const BLOCK: usize = 480; // 10 мс на 48 кГц

/// Наскільки дозволено приглушувати шум, дБ. Менше — природніше, більше — тихіше тло.
const LIMITS: [f32; 3] = [12.0, 24.0, 100.0];
/// Стільки рівнів, разом із вимкненим.
pub const LEVELS: u8 = LIMITS.len() as u8 + 1;

#[derive(Default)]
pub struct Cleaner {
    /// Завантажується близько 0,1 с, тому лише коли знадобиться.
    model: Option<DfTract>,
    level: u8,
    out: Array2<f32>,
}

impl Cleaner {
    /// `level`: 0 — вимкнено, далі сильніше. Рівень можна міняти посеред розмови.
    pub fn process(&mut self, block: &mut [f32; BLOCK], level: u8) -> Result<(), String> {
        let Some(limit) = level.checked_sub(1).and_then(|i| LIMITS.get(usize::from(i))) else {
            self.level = 0;
            return Ok(());
        };
        let failed = |e| format!("шумоподавлення не працює: {e}");
        let model = if let Some(model) = &mut self.model {
            model
        } else {
            self.out = Array2::zeros((1, BLOCK));
            let model = DfTract::new(DfParams::default(), &RuntimeParams::default_with_ch(1));
            self.model.insert(model.map_err(failed)?)
        };
        if self.level != level {
            self.level = level;
            model.set_atten_lim(*limit);
        }
        if let Ok(input) = ArrayView2::from_shape((1, BLOCK), block.as_slice()) {
            model.process(input, self.out.view_mut()).map_err(failed)?;
            block.iter_mut().zip(&self.out).for_each(|(to, from)| *to = *from);
        }
        Ok(())
    }
}

const TAPS: usize = 16;
const RATIO: usize = 3;

/// 16 кГц → 48 кГц.
pub struct Upsampler {
    phases: [[f32; TAPS]; RATIO],
    history: VecDeque<f32>,
}

impl Upsampler {
    pub fn new() -> Self {
        let center = (TAPS * RATIO - 1) as f32 / 2.0;
        let tap = |i: usize| {
            let x = (i as f32 - center) / RATIO as f32 * std::f32::consts::PI;
            let window = (i as f32 + 0.5) / (TAPS * RATIO) as f32 * std::f32::consts::TAU;
            let blackman = 0.42 - 0.5 * window.cos() + 0.08 * (2.0 * window).cos();
            if x.abs() < 1e-6 { blackman } else { x.sin() / x * blackman }
        };
        let phases = std::array::from_fn(|phase| {
            let taps: [f32; TAPS] = std::array::from_fn(|t| tap(t * RATIO + phase));
            let sum: f32 = taps.iter().sum();
            taps.map(|t| t / sum)
        });
        Self { phases, history: VecDeque::from([0.0; TAPS]) }
    }

    pub fn feed(&mut self, samples: &[f32], out: &mut impl Extend<f32>) {
        for sample in samples {
            self.history.pop_back();
            self.history.push_front(*sample);
            let mix = |taps: &[f32; TAPS]| taps.iter().zip(&self.history).map(|(t, h)| t * h).sum::<f32>();
            out.extend(self.phases.iter().map(mix));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
    }

    #[test]
    fn upsampling_keeps_tone() {
        let mut out = vec![];
        let tone = |i: usize, rate: f32| (i as f32 / rate * 1000.0 * std::f32::consts::TAU).sin();
        let input: Vec<f32> = (0..1600).map(|i| tone(i, 16_000.0)).collect();
        Upsampler::new().feed(&input, &mut out);
        assert_eq!(out.len(), 4800);
        // Фільтр затримує звук; порівнюємо з тоном, зсунутим на цю затримку.
        let delay = (TAPS * RATIO - 1) as f32 / 2.0;
        let shifted = |i: usize| ((i as f32 - delay) / 48_000.0 * 1000.0 * std::f32::consts::TAU).sin();
        let error: Vec<f32> = (200..4800).map(|i| out[i] - shifted(i)).collect();
        assert!(rms(&error) < 0.01, "{}", rms(&error));
    }

    #[test]
    fn stronger_level_leaves_less_noise() {
        let mut seed = 1u32;
        let mut noise = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) as f32 / 65_536.0 * 0.1 - 0.05
        };
        let input: Vec<[f32; BLOCK]> = (0..150).map(|_| std::array::from_fn(|_| noise())).collect();
        let left = |level| {
            let mut cleaner = Cleaner::default();
            let clean = |block: &[f32; BLOCK]| {
                let mut block = *block;
                cleaner.process(&mut block, level).unwrap();
                block
            };
            let out: Vec<_> = input.iter().map(clean).collect();
            rms(out[100..].as_flattened())
        };
        let levels: Vec<f32> = (0..LEVELS).map(left).collect();
        assert!((levels[0] - rms(input[100..].as_flattened())).abs() < 1e-6);
        assert!(levels.is_sorted_by(|a, b| *a > *b * 1.5), "{levels:?}");
    }
}
