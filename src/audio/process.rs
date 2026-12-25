//! Mikrofon temizliği: WebRTC yankı engelleyici + gürültü + otomatik seviye,
//! "güçlü" modda üstüne RNNoise.

use nnnoiseless::DenoiseState;
use sonora::{
    AudioProcessing, Config, StreamConfig,
    config::{
        AdaptiveDigital, EchoCanceller, GainController2, HighPassFilter, MaxProcessingRate, NoiseSuppression,
        NoiseSuppressionLevel, Pipeline,
    },
};

use super::{RATE, STEP, Settings};
use crate::store::Noise;

pub struct Processor {
    apm: AudioProcessing,
    applied: Option<(Noise, bool, bool)>,
    rnn: Option<Box<DenoiseState<'static>>>,
}

fn config(noise: Noise, echo: bool, agc: bool) -> Config {
    Config {
        pipeline: Pipeline {
            // Varsayılan 32 kHz tizleri keser; biz tam bant istiyoruz.
            maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz,
            multi_channel_render: false,
            multi_channel_capture: false,
            ..Default::default()
        },
        high_pass_filter: Some(HighPassFilter::default()),
        echo_canceller: echo.then(EchoCanceller::default),
        // Güçlü modda sabit uğultuyu bu alır, klavye ve köpek gibi anlık sesleri RNNoise.
        noise_suppression: (noise != Noise::Off).then(|| NoiseSuppression {
            level: if noise == Noise::Strong { NoiseSuppressionLevel::Moderate } else { NoiseSuppressionLevel::High },
            ..Default::default()
        }),
        gain_controller2: agc.then(|| GainController2 {
            adaptive_digital: Some(AdaptiveDigital {
                max_gain_db: 30.0,
                initial_gain_db: 8.0,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

impl Processor {
    pub fn new() -> Self {
        Self { apm: Self::build(Config::default()), applied: None, rnn: None }
    }

    fn build(c: Config) -> AudioProcessing {
        AudioProcessing::builder()
            .config(c)
            .capture_config(StreamConfig::new(RATE as u32, 1))
            .render_config(StreamConfig::new(RATE as u32, 2))
            .build()
    }

    /// Aygıt değişti: eski oda/yankı modeli artık yanlış.
    pub fn reset(&mut self) {
        self.applied = None;
    }

    pub fn render(&mut self, out: &[f32; STEP * 2]) {
        let mut l = [0f32; STEP];
        let mut r = [0f32; STEP];
        for (i, c) in out.chunks_exact(2).enumerate() {
            l[i] = c[0];
            r[i] = c[1];
        }
        let (mut a, mut b) = ([0f32; STEP], [0f32; STEP]);
        let _ = self.apm.process_render_f32(&[&l, &r], &mut [&mut a, &mut b]);
    }

    pub fn capture(&mut self, pcm: &mut [f32; STEP], s: &Settings) {
        let want = (s.noise, s.echo, s.agc);
        if self.applied != Some(want) {
            self.apm = Self::build(config(s.noise, s.echo, s.agc));
            self.rnn = (s.noise == Noise::Strong).then(DenoiseState::new);
            self.applied = Some(want);
        }
        let src = *pcm;
        if let Err(e) = self.apm.process_capture_f32(&[&src], &mut [&mut pcm[..]]) {
            log::debug!("apm: {e:?}");
            *pcm = src;
        }
        if let Some(r) = &mut self.rnn {
            let i = pcm.map(|x| x * 32768.0);
            let mut o = [0f32; STEP];
            r.process_frame(&mut o, &i);
            for (p, x) in pcm.iter_mut().zip(o) {
                *p = (x / 32768.0).clamp(-1.0, 1.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(noise: Noise) -> Settings {
        Settings {
            input: None,
            output: None,
            noise,
            echo: true,
            agc: false,
            in_gain: 1.0,
            out_gain: 1.0,
            sounds: true,
        }
    }
    fn rms(v: &[f32]) -> f32 {
        (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt()
    }
    /// Konuşmaya benzeyen: hece hece, geniş bantlı.
    fn speechy(i: usize, seed: u32) -> f32 {
        let t = i as f32 / 48_000.0;
        let env = ((t * 3.1 + seed as f32).sin().max(0.0)).powi(2);
        let mut v = 0.0;
        for h in 1..18 {
            v += (t * std::f32::consts::TAU * (130.0 + seed as f32 * 23.0) * h as f32 + h as f32).sin() / h as f32;
        }
        v * env * 0.15
    }

    #[test]
    fn echo_is_cancelled() {
        let mut p = Processor::new();
        let s = set(Noise::Off);
        let delay = 48 * 60; // hoparlörden mikrofona 60 ms
        let mut hist = vec![0f32; delay];
        let (mut before, mut after) = (vec![], vec![]);
        for f in 0..1200 {
            let mut far = [0f32; STEP * 2];
            for i in 0..STEP {
                let v = speechy(f * STEP + i, 1);
                far[i * 2] = v;
                far[i * 2 + 1] = v;
                hist.push(v);
            }
            p.render(&far);
            let at = hist.len() - STEP - delay;
            let mut mic: [f32; STEP] = std::array::from_fn(|i| hist[at + i] * 0.4);
            if f > 700 {
                before.extend(mic);
            }
            p.capture(&mut mic, &s);
            if f > 700 {
                after.extend(mic);
            }
        }
        let db = 20.0 * (rms(&after) / rms(&before)).log10();
        assert!(db < -20.0, "yankı yalnız {db:.1} dB azaldı");
    }

    #[test]
    fn noise_drops_speech_stays() {
        for mode in [Noise::Normal, Noise::Strong] {
            let mut p = Processor::new();
            let s = set(mode);
            let mut x = 1u32;
            let (mut nb, mut na) = (vec![], vec![]);
            for f in 0..600 {
                let mut mic: [f32; STEP] = std::array::from_fn(|_| {
                    x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                    (x >> 8) as f32 / (1u32 << 24) as f32 * 0.04 - 0.02
                });
                if f > 400 {
                    nb.extend(mic);
                }
                p.capture(&mut mic, &s);
                if f > 400 {
                    na.extend(mic);
                }
            }
            let db = 20.0 * (rms(&na).max(1e-9) / rms(&nb)).log10();
            assert!(db < -10.0, "{mode:?}: gürültü {db:.1} dB");
        }
    }
}
