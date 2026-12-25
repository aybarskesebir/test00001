//! Gecikme tamponu. Ağ düzensizse derinleşir, sakinleşince kendini kısaltır;
//! kısaltırken perdeyi bozmadan bir dalga boyunu atlar (WSOLA).

use std::{
    collections::{BTreeMap, VecDeque},
    time::Instant,
};

use anyhow::Result;
use bytes::Bytes;

use super::{FRAME, RATE, STEP};

const MAX_TARGET: usize = 10;

pub struct Jitter {
    dec: opus::Decoder,
    ch: usize,
    buf: BTreeMap<u32, Bytes>,
    next: Option<u32>,
    out: VecDeque<f32>,
    target: usize,
    /// (varış anı, varış - beklenen) ms
    transit: VecDeque<(Instant, f64)>,
    t0: Instant,
    conceal: usize,
    /// Son bir saniyede tamponun en sığ hali
    shallow: VecDeque<usize>,
    lost: f32,
    total: f32,
    last_push: Instant,
    pushes: u32,
}

impl Jitter {
    pub fn new(ch: usize) -> Result<Self> {
        let c = if ch == 2 { opus::Channels::Stereo } else { opus::Channels::Mono };
        Ok(Self {
            dec: opus::Decoder::new(RATE as u32, c)?,
            ch,
            buf: BTreeMap::new(),
            next: None,
            out: VecDeque::new(),
            target: 2,
            transit: VecDeque::new(),
            t0: Instant::now(),
            conceal: 0,
            shallow: VecDeque::new(),
            lost: 0.0,
            total: 0.0,
            last_push: Instant::now(),
            pushes: 0,
        })
    }

    pub fn push(&mut self, seq: u32, data: Bytes, redundant: bool) {
        self.push_at(Instant::now(), seq, data, redundant);
    }

    fn push_at(&mut self, now: Instant, seq: u32, data: Bytes, redundant: bool) {
        if let Some(n) = self.next {
            if seq < n {
                // Karşı taraf uygulamayı yeniden açtıysa sıra başa döner.
                if n - seq > 250 && !redundant {
                    self.resync();
                } else {
                    return;
                }
            } else if seq - n > 250 {
                self.resync();
            }
        }
        if !redundant {
            // Susturma arasından sonra eski zamanlama işe yaramaz.
            if now.saturating_duration_since(self.last_push).as_millis() > 500 {
                self.transit.clear();
            }
            self.last_push = now;
            let ms = now.saturating_duration_since(self.t0).as_secs_f64() * 1000.0 - seq as f64 * 20.0;
            self.transit.push_back((now, ms));
            while self.transit.front().is_some_and(|x| (now - x.0).as_secs_f32() > 4.0) {
                self.transit.pop_front();
            }
            // Pencere boyu sabitlenince uzunluğa bakmak hiç tetiklemeyebilir; ayrı say.
            self.pushes = self.pushes.wrapping_add(1);
            if self.pushes % 8 == 0 {
                self.retarget();
            }
        }
        self.buf.entry(seq).or_insert(data);
        while self.buf.len() > 60 {
            self.buf.pop_first();
        }
    }

    fn resync(&mut self) {
        self.buf.clear();
        self.transit.clear();
        self.next = None;
    }

    fn retarget(&mut self) {
        let mut v: Vec<f64> = self.transit.iter().map(|x| x.1).collect();
        if v.len() < 10 {
            return;
        }
        v.sort_by(f64::total_cmp);
        let spread = v[(v.len() - 1) * 97 / 100] - v[0];
        let want = (1 + (spread / 20.0).ceil() as usize).clamp(2, MAX_TARGET);
        // Yükseltmek acil, düşürmek değil.
        if want > self.target {
            self.target = want;
        } else if want + 1 < self.target {
            self.target -= 1;
        }
    }

    fn depth(&self) -> usize {
        match (self.next, self.buf.last_key_value()) {
            (Some(n), Some((l, _))) => (l + 1).saturating_sub(n) as usize,
            (None, Some((l, _))) => self.buf.first_key_value().map_or(0, |(f, _)| (l - f + 1) as usize),
            _ => 0,
        }
    }

    fn plc(&mut self) -> Vec<f32> {
        let mut v = vec![0f32; FRAME * self.ch];
        // Boş paket = Opus'un kendi kayıp gizlemesi
        let _ = self.dec.decode_float(&[], &mut v, false);
        v
    }

    fn decode(&mut self, b: &[u8]) -> Vec<f32> {
        let mut v = vec![0f32; FRAME * self.ch];
        if let Err(e) = self.dec.decode_float(b, &mut v, false) {
            log::debug!("opus çöz: {e}");
            v.fill(0.0);
        }
        v
    }

    /// Sıradaki çerçeve; tampon boşsa `None`.
    fn next_frame(&mut self) -> Option<Vec<f32>> {
        let n = self.next?;
        self.total = self.total * 0.998 + 1.0;
        self.lost *= 0.998;
        if let Some(b) = self.buf.remove(&n) {
            self.next = Some(n + 1);
            self.conceal = 0;
            return Some(self.decode(&b));
        }
        if self.buf.is_empty() {
            return None;
        }
        // Sonrakiler gelmiş, bu gelmemiş: kayıp.
        self.next = Some(n + 1);
        self.lost += 1.0;
        Some(self.plc())
    }

    /// 10 ms doldurur.
    pub fn pull(&mut self, out: &mut [f32]) {
        let need = STEP * self.ch;
        while self.out.len() < need {
            if self.next.is_none() {
                if self.depth() < self.target {
                    break;
                }
                self.next = self.buf.first_key_value().map(|x| *x.0);
                self.shallow.clear();
            }
            let d = self.depth();
            self.shallow.push_back(d);
            if self.shallow.len() > 50 {
                self.shallow.pop_front();
            }
            match self.next_frame() {
                Some(f) => {
                    let min = self.shallow.iter().copied().min().unwrap_or(0);
                    // Az fazlaysa emin olana kadar bekle, çok fazlaysa hızlı erit.
                    let sure = match min.saturating_sub(self.target) {
                        0..=1 => 50,
                        2..=3 => 22,
                        _ => 10,
                    };
                    let deep = self.shallow.len() >= sure && min > self.target;
                    if deep || d > self.target + 12 {
                        if let Some(g) = self.next_frame() {
                            self.out.extend(shorten(&f, &g, self.ch));
                            self.shallow.clear();
                            continue;
                        }
                    }
                    self.out.extend(f);
                }
                None => {
                    self.conceal += 1;
                    if self.conceal > 4 {
                        self.next = None;
                        self.conceal = 0;
                        break;
                    }
                    // Geç gelen paket atılmasın diye sıra ilerlemez, sadece zaman uzar.
                    let f = self.plc();
                    self.out.extend(f);
                }
            }
        }
        for (o, v) in out.iter_mut().zip(self.out.drain(..need.min(self.out.len()))) {
            *o = v;
        }
    }

    pub fn loss_permille(&self) -> u32 {
        if self.total < 20.0 { 0 } else { (self.lost / self.total * 1000.0) as u32 }
    }

    pub fn delay_ms(&self) -> u32 {
        (self.depth() * 20 + self.out.len() / self.ch * 1000 / RATE) as u32
    }
}

/// Ardışık iki çerçeveyi bir dalga boyu atlayarak birleştirir.
fn shorten(a: &[f32], b: &[f32], ch: usize) -> Vec<f32> {
    let x: Vec<f32> = a.iter().chain(b).copied().collect();
    let n = x.len() / ch;
    let m: Vec<f32> = x.chunks_exact(ch).map(|c| c.iter().sum::<f32>()).collect();
    const P: usize = 480;
    const F: usize = 240;
    let score = |l: usize| {
        let (mut xy, mut yy) = (0f32, 1e-9f32);
        for i in (0..F).step_by(2) {
            xy += m[P + i] * m[P + l + i];
            yy += m[P + l + i] * m[P + l + i];
        }
        xy / yy.sqrt()
    };
    let mut best = (f32::MIN, 720);
    for l in (480..=n - P - F).step_by(3) {
        let s = score(l);
        if s > best.0 {
            best = (s, l);
        }
    }
    let l = best.1;
    let mut o = Vec::with_capacity(x.len() - l * ch);
    o.extend_from_slice(&x[..P * ch]);
    for i in 0..F {
        let k = i as f32 / F as f32;
        for c in 0..ch {
            o.push(x[(P + i) * ch + c] * (1.0 - k) + x[(P + l + i) * ch + c] * k);
        }
    }
    o.extend_from_slice(&x[(P + l + F) * ch..]);
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(freq: f32, frames: usize) -> Vec<Bytes> {
        let mut e = opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::Voip).unwrap();
        e.set_bitrate(opus::Bitrate::Bits(96_000)).unwrap();
        (0..frames)
            .map(|f| {
                let p: Vec<f32> = (0..FRAME)
                    .map(|i| ((f * FRAME + i) as f32 * freq / 48_000.0 * std::f32::consts::TAU).sin() * 0.4)
                    .collect();
                e.encode_vec_float(&p, 1000).unwrap().into()
            })
            .collect()
    }

    fn click(v: &[f32]) -> f32 {
        // İkinci fark: sinüste küçük, çıtırtıda büyük.
        v.windows(3).map(|w| (w[2] - 2.0 * w[1] + w[0]).abs()).fold(0.0, f32::max)
    }

    #[test]
    fn single_losses_recovered_by_redundancy() {
        let fr = tone(300.0, 100);
        let mut j = Jitter::new(1).unwrap();
        let mut out = vec![];
        for i in 0..100u32 {
            if i % 7 != 3 {
                if i > 0 {
                    j.push(i - 1, fr[i as usize - 1].clone(), true);
                }
                j.push(i, fr[i as usize].clone(), false);
            }
            for _ in 0..2 {
                let mut b = [0f32; STEP];
                j.pull(&mut b);
                out.extend(b);
            }
        }
        assert_eq!(j.loss_permille(), 0);
        let c = click(&out[48_000..]);
        assert!(c < 0.01, "çıtırtı {c}");
    }

    #[test]
    fn shortening_is_seamless() {
        let fr = tone(220.0, 4);
        let mut d = opus::Decoder::new(48_000, opus::Channels::Mono).unwrap();
        let v: Vec<Vec<f32>> = fr
            .iter()
            .map(|b| {
                let mut o = vec![0f32; FRAME];
                d.decode_float(b, &mut o, false).unwrap();
                o
            })
            .collect();
        let s = shorten(&v[2], &v[3], 1);
        assert!(s.len() < 1920 - 470);
        assert!(click(&s) < 0.01, "{}", click(&s));
    }

    #[test]
    fn backlog_drains_and_bad_input_is_harmless() {
        let fr = tone(300.0, 500);
        let mut j = Jitter::new(1).unwrap();
        let t0 = Instant::now();
        let at = |i: u32| t0 + std::time::Duration::from_millis(600 + i as u64 * 20);
        // Hat 600 ms donmuş, hepsi bir anda geliyor.
        for i in 0..30u32 {
            j.push_at(at(29), i, fr[i as usize].clone(), false);
        }
        let mut b = [0f32; STEP];
        for i in 30..500u32 {
            j.pull(&mut b);
            j.pull(&mut b);
            j.push_at(at(i), i, fr[i as usize].clone(), false);
        }
        assert!(j.delay_ms() <= 100, "gecikme {} ms'de takılı kaldı", j.delay_ms());
        j.push(600, Bytes::from_static(&[0xff; 40]), false);
        j.push(5_000_000, Bytes::new(), false);
        for _ in 0..200 {
            j.pull(&mut b);
        }
    }
}
