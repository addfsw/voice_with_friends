//! Простейший потоковый ресемплер с линейной интерполяцией.
//!
//! Звуковые карты на Windows обычно работают на 48 кГц, но бывают и 44,1 кГц,
//! а Opus мы кормим ровно 48 кГц. Для голоса линейной интерполяции хватает;
//! при понижении частоты без фильтра возможен лёгкий алиасинг на верхах,
//! но в полосе речи (до ~8 кГц) он не слышен. Позже можно заменить на `rubato`.

/// Простой биквадратный ФНЧ Баттерворта 2-го порядка (Direct Form II Transposed).
#[derive(Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn lowpass(sample_rate: u32, cutoff_hz: f64) -> Self {
        let w0 = std::f64::consts::TAU * cutoff_hz / sample_rate as f64;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / std::f64::consts::SQRT_2;
        let a0 = 1.0 + alpha;
        let b0 = (1.0 - cos_w0) * 0.5 / a0;
        let b1 = (1.0 - cos_w0) / a0;
        let b2 = b0;
        let a1 = -2.0 * cos_w0 / a0;
        let a2 = (1.0 - alpha) / a0;
        Self { b0, b1, b2, a1, a2, z1: 0.0, z2: 0.0 }
    }

    #[inline]
    fn process(&mut self, sample: f32) -> f32 {
        let x = if sample.is_finite() { f64::from(sample) } else { 0.0 };
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        let out = y as f32;
        if !out.is_finite() || !self.z1.is_finite() || !self.z2.is_finite() {
            self.z1 = 0.0;
            self.z2 = 0.0;
            return 0.0;
        }
        out
    }
}

pub struct Resampler {
    /// Сколько входных сэмплов приходится на один выходной.
    step: f64,
    /// Положение следующего выходного сэмпла между `prev` (0.0) и текущим входным (1.0).
    pos: f64,
    prev: f32,
    rates: (u32, u32),
    /// ФНЧ перед прореживанием (`from_rate > to_rate`).
    lowpass: Option<Biquad>,
}

impl Resampler {
    pub fn new(from_rate: u32, to_rate: u32) -> Self {
        if from_rate == 0 || to_rate == 0 || from_rate == to_rate {
            return Self {
                step: 1.0,
                pos: 0.0,
                prev: 0.0,
                rates: (from_rate, to_rate),
                lowpass: None,
            };
        }
        let lowpass =
            (from_rate > to_rate).then(|| Biquad::lowpass(from_rate, 0.42 * to_rate as f64));
        Self {
            step: from_rate as f64 / to_rate as f64,
            pos: 0.0,
            prev: 0.0,
            rates: (from_rate, to_rate),
            lowpass,
        }
    }

    /// При смене маршрута начинаем интерполяцию заново, без сэмплов старого устройства.
    pub(crate) fn set_rates(&mut self, from: u32, to: u32) {
        if self.rates != (from, to) {
            *self = Self::new(from, to);
        }
    }

    /// Подаёт один входной сэмпл; `out` вызывается для каждого готового выходного
    /// (0, 1 или несколько раз). Не выделяет память — можно звать из аудиопотока.
    #[inline]
    pub fn push(&mut self, sample: f32, mut out: impl FnMut(f32)) {
        let sample = if sample.is_finite() { sample } else { 0.0 };
        if self.rates.0 == 0 || self.rates.1 == 0 || self.rates.0 == self.rates.1 {
            out(sample);
            return;
        }
        let sample = match self.lowpass.as_mut() {
            Some(filter) => filter.process(sample),
            None => sample,
        };
        let sample = if sample.is_finite() { sample } else { 0.0 };
        if !self.prev.is_finite() {
            self.prev = 0.0;
        }
        while self.pos < 1.0 {
            out(self.prev + (sample - self.prev) * self.pos as f32);
            self.pos += self.step;
        }
        self.pos -= 1.0;
        self.prev = sample;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(from: u32, to: u32, n: usize) -> Vec<f32> {
        let mut r = Resampler::new(from, to);
        let mut out = Vec::new();
        for i in 0..n {
            r.push(i as f32, |s| out.push(s));
        }
        out
    }

    #[test]
    fn same_rate_is_passthrough() {
        assert_eq!(run(48_000, 48_000, 5), vec![0.0, 1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn output_length_follows_ratio() {
        let out = run(44_100, 48_000, 44_100);
        assert!((out.len() as i64 - 48_000).abs() <= 1, "{}", out.len());
        let out = run(48_000, 44_100, 48_000);
        assert!((out.len() as i64 - 44_100).abs() <= 1, "{}", out.len());
    }

    #[test]
    fn rate_change_resets_phase_only_on_switch() {
        let mut resampler = Resampler::new(48_000, 48_000);
        let mut out = vec![];
        for sample in 0..4 {
            resampler.set_rates(16_000, 48_000);
            resampler.push(sample as f32, |s| out.push(s));
        }
        assert_eq!(out, run(16_000, 48_000, 4));
        out.clear();
        resampler.set_rates(48_000, 8_000);
        for sample in 0..12 {
            resampler.push(sample as f32, |s| out.push(s));
        }
        assert_eq!(out, run(48_000, 8_000, 12));
    }

    #[test]
    fn interpolates_linearly() {
        // Удвоение частоты: между соседними входными сэмплами появляется середина.
        let out = run(24_000, 48_000, 4);
        // Первые два выхода — разгон от начального нулевого сэмпла.
        assert_eq!(out, vec![0.0, 0.0, 0.0, 0.5, 1.0, 1.5, 2.0, 2.5]);
    }

    #[test]
    fn zero_rate_does_not_hang_and_downsampling_attenuates_high_freq() {
        let mut r0 = Resampler::new(0, 48_000);
        let mut emitted = 0usize;
        r0.push(0.5, |s| {
            emitted += 1;
            assert!(emitted <= 1, "Resampler::new(0, 48000) завис в цикле");
            assert!(s.is_finite());
        });

        let mut r1 = Resampler::new(48_000, 0);
        let mut out_zero = Vec::new();
        r1.push(0.5, |s| out_zero.push(s));
        r1.push(0.25, |s| out_zero.push(s));
        assert!(out_zero.iter().all(|s| s.is_finite()));
        assert_eq!(out_zero.len(), 2);

        // Cosine at 12 kHz sampled at 48 kHz aliases to full-amplitude ±1 at 8 kHz with raw decimation.
        let input: Vec<f32> = (0..4_800)
            .map(|i| (std::f32::consts::TAU * 12_000.0 * i as f32 / 48_000.0).cos())
            .collect();
        let raw_decimated: Vec<f32> = input.iter().step_by(6).copied().collect();
        let mut down = Resampler::new(48_000, 8_000);
        let mut filtered = Vec::new();
        for &s in &input {
            down.push(s, |y| filtered.push(y));
        }
        let rms = |xs: &[f32]| (xs.iter().map(|s| s * s).sum::<f32>() / xs.len() as f32).sqrt();
        let raw_rms = rms(&raw_decimated[80..]);
        let filt_rms = rms(&filtered[80..]);
        let attenuation_db = 20.0 * (raw_rms / filt_rms.max(1e-12)).log10();
        assert!(
            attenuation_db >= 15.0,
            "12 kHz attenuated only {attenuation_db:.1} dB (raw={raw_rms:.4}, filtered={filt_rms:.4})"
        );
    }

    #[test]
    fn non_finite_sample_does_not_latch_downsampling_biquad() {
        let mut r = Resampler::new(96_000, 48_000);
        let mut out = Vec::new();
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MAX] {
            r.push(bad, |s| out.push(s));
        }
        assert!(out.iter().all(|s| s.is_finite()), "non-finite output on bad inputs: {out:?}");

        out.clear();
        for i in 0..960 {
            let s = 0.5 * (std::f32::consts::TAU * 440.0 * i as f32 / 96_000.0).sin();
            r.push(s, |y| out.push(y));
        }
        assert!(!out.is_empty());
        assert!(out.iter().all(|s| s.is_finite()), "biquad latched non-finite state");
        let peak = out[100..].iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.2, "signal did not recover after non-finite sample: peak={peak}");
    }
}
