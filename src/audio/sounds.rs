//! Kısa arayüz sesleri. Dosya yok, hepsi burada sentezleniyor.

use super::RATE;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sound {
    Join,
    Leave,
    Mute,
    Unmute,
    Message,
    ShareOn,
}

/// (başlangıç ms, frekans)
fn notes(s: Sound) -> &'static [(u32, f32)] {
    match s {
        Sound::Join => &[(0, 523.25), (90, 783.99)],
        Sound::Leave => &[(0, 659.25), (90, 440.0)],
        Sound::Mute => &[(0, 330.0)],
        Sound::Unmute => &[(0, 494.0)],
        Sound::Message => &[(0, 880.0), (70, 1174.66)],
        Sound::ShareOn => &[(0, 587.33), (80, 739.99), (160, 880.0)],
    }
}

pub struct Voice {
    s: Sound,
    n: usize,
}

const DECAY: f32 = 0.09;

impl Voice {
    pub fn new(s: Sound) -> Self {
        Self { s, n: 0 }
    }
    pub fn done(&self) -> bool {
        let last = notes(self.s).last().map_or(0, |x| x.0) as usize;
        self.n > (last + 450) * RATE / 1000
    }
    pub fn render(&mut self, out: &mut [f32]) {
        for o in out.chunks_exact_mut(2) {
            let mut v = 0.0;
            for (ms, f) in notes(self.s) {
                let Some(k) = self.n.checked_sub(*ms as usize * RATE / 1000) else { continue };
                let t = k as f32 / RATE as f32;
                let env = (t / 0.004).min(1.0) * (-t / DECAY).exp();
                let w = t * f * std::f32::consts::TAU;
                v += (w.sin() + 0.25 * (w * 2.0).sin()) * env * 0.11;
            }
            o[0] += v;
            o[1] += v;
            self.n += 1;
        }
    }
}
