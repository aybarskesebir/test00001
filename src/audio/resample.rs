//! Akış halinde çalışan pencereli-sinc örnekleme hızı çevirici.

const TAPS: usize = 32;
const PHASES: usize = 512;

pub struct Resampler {
    ch: usize,
    step: f64,
    pos: f64,
    hist: Vec<f32>,
    table: Vec<f32>,
    same: bool,
}

impl Resampler {
    pub fn new(from: usize, to: usize, ch: usize) -> Self {
        let step = from as f64 / to as f64;
        let cut = (to as f64 / from as f64).min(1.0) * 0.94;
        let mut table = vec![0f32; (PHASES + 1) * TAPS];
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let row = &mut table[p * TAPS..(p + 1) * TAPS];
            let mut sum = 0.0;
            for (k, r) in row.iter_mut().enumerate() {
                let x = k as f64 - (TAPS / 2 - 1) as f64 - frac;
                let s = if x.abs() < 1e-9 { 1.0 } else { (std::f64::consts::PI * x * cut).sin() / (std::f64::consts::PI * x * cut) };
                let w = (x / (TAPS / 2) as f64).clamp(-1.0, 1.0);
                // Blackman
                let win = 0.42 + 0.5 * (std::f64::consts::PI * w).cos() + 0.08 * (2.0 * std::f64::consts::PI * w).cos();
                *r = (s * win) as f32;
                sum += s * win;
            }
            for r in row.iter_mut() {
                *r /= sum as f32;
            }
        }
        Self { ch, step, pos: 0.0, hist: vec![0.0; TAPS * ch], table, same: from == to }
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.same {
            out.extend_from_slice(input);
            return;
        }
        self.hist.extend_from_slice(input);
        let n = self.hist.len() / self.ch;
        while (self.pos as usize) + TAPS <= n {
            let i = self.pos as usize;
            let f = (self.pos - i as f64) * PHASES as f64;
            let p = f as usize;
            let k = (f - p as f64) as f32;
            let (a, b) = (&self.table[p * TAPS..(p + 1) * TAPS], &self.table[(p + 1) * TAPS..(p + 2) * TAPS]);
            for c in 0..self.ch {
                let mut s = 0.0;
                for t in 0..TAPS {
                    s += self.hist[(i + t) * self.ch + c] * (a[t] + (b[t] - a[t]) * k);
                }
                out.push(s);
            }
            self.pos += self.step;
        }
        let drop = (self.pos as usize).min(n);
        self.hist.drain(..drop * self.ch);
        self.pos -= drop as f64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sine_survives_common_rates() {
        for (from, to) in [(44_100, 48_000), (48_000, 44_100), (16_000, 48_000), (24_000, 48_000), (96_000, 48_000)] {
            let mut r = Resampler::new(from, to, 1);
            let mut out = vec![];
            let src: Vec<f32> =
                (0..from).map(|i| (i as f32 * 1000.0 / from as f32 * std::f32::consts::TAU).sin()).collect();
            for c in src.chunks(441) {
                r.process(c, &mut out);
            }
            assert!((out.len() as i64 - to as i64).abs() < 60, "{from}->{to}: {}", out.len());
            // En iyi oturan 1 kHz sinüsü çıkar, kalanı ölç.
            let v = &out[2000..out.len() - 2000];
            let w = 1000.0 / to as f64 * std::f64::consts::TAU;
            let (mut a, mut b) = (0.0, 0.0);
            for (i, x) in v.iter().enumerate() {
                a += *x as f64 * (i as f64 * w).sin();
                b += *x as f64 * (i as f64 * w).cos();
            }
            let n = v.len() as f64;
            let (a, b) = (a * 2.0 / n, b * 2.0 / n);
            let e: f64 = v
                .iter()
                .enumerate()
                .map(|(i, x)| (*x as f64 - a * (i as f64 * w).sin() - b * (i as f64 * w).cos()).powi(2))
                .sum::<f64>()
                / n;
            let snr = 10.0 * (0.5 / e).log10();
            assert!(snr > 55.0, "{from}->{to}: {snr:.0} dB");
        }
    }
}
