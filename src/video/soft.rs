//! Linux geliştirme/test arka ucu: yazılım H.264 ve sentetik görüntü.
//! Mac ve Windows build'lerinde bu dosya derlenmez.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use openh264::{
    OpenH264API,
    encoder::{BitRate, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, RateControlMode, UsageType},
    formats::{YUVSlices, YUVSource},
};
use parking_lot::Mutex;

use super::*;

pub fn can_decode_hevc() -> bool {
    false
}
pub fn can_encode_hevc() -> bool {
    false
}
pub fn list_cameras() -> Vec<(String, String)> {
    vec![("test".into(), "Deneme kamerası".into())]
}
pub fn list_screens() -> Result<Vec<TargetInfo>> {
    let t = |w, h, s: &str| TargetInfo {
        target: Target::Test { w, h, fps: 60 },
        title: s.into(),
        detail: format!("{w} × {h}"),
    };
    Ok(vec![t(3840, 2160, "Ekran 1 (deneme)"), t(1280, 720, "Pencere (deneme)")])
}

struct Ctl {
    cfg: Mutex<Option<EncCfg>>,
    active: AtomicBool,
    key: AtomicBool,
    stop: AtomicBool,
}

struct Synth {
    ctl: Arc<Ctl>,
    native: (u32, u32, u32),
}

impl Drop for Synth {
    fn drop(&mut self) {
        self.ctl.stop.store(true, Ordering::Relaxed);
    }
}

impl Source for Synth {
    fn native(&self) -> (u32, u32, u32) {
        self.native
    }
    fn configure(&mut self, cfg: &EncCfg) {
        *self.ctl.cfg.lock() = Some(*cfg);
    }
    fn set_bitrate(&mut self, bps: u32) {
        if let Some(c) = self.ctl.cfg.lock().as_mut() {
            c.bps = bps;
        }
    }
    fn set_active(&mut self, on: bool) {
        self.ctl.active.store(on, Ordering::Relaxed);
    }
    fn request_key(&self) {
        self.ctl.key.store(true, Ordering::Relaxed);
    }
}

pub fn open(target: &Target, sinks: Arc<Sinks>) -> Result<Box<dyn Source>> {
    let native = match target {
        Target::Test { w, h, fps } => (*w, *h, *fps),
        Target::Camera(_) => (1280, 720, 30),
        _ => bail!("bu platformda ekran yakalama yok"),
    };
    let ctl = Arc::new(Ctl {
        cfg: Mutex::new(None),
        active: AtomicBool::new(false),
        key: AtomicBool::new(true),
        stop: AtomicBool::new(false),
    });
    let c = ctl.clone();
    let cam = matches!(target, Target::Camera(_));
    std::thread::Builder::new().name("telsiz-sentetik".into()).spawn(move || synth(c, sinks, native, cam))?;
    Ok(Box::new(Synth { ctl, native }))
}

/// Kare numarasını sol üste 16 bitlik blok olarak yazar; testler okuyup
/// gerçekten sıralı ve eksiksiz geldiğini doğrular.
const CODE_BLOCK: usize = 16;

fn draw(y: &mut [u8], u: &mut [u8], v: &mut [u8], w: usize, h: usize, n: u64, cam: bool, noisy: bool) {
    let t = n as f32 / 60.0;
    for (j, row) in y.chunks_exact_mut(w).enumerate() {
        let base = 40 + (j * 90 / h) as u8;
        row.fill(base);
    }
    let (cu, cv) = if cam { (118, 142) } else { (138, 116) };
    u.fill(cu);
    v.fill(cv);
    let s = h / 5;
    let bx = ((t.sin() * 0.5 + 0.5) * (w - s) as f32) as usize;
    let by = h / 2 - s / 2;
    for j in by..by + s {
        y[j * w + bx..j * w + bx + s].fill(210);
    }
    let (cw, cs) = (w / 2, s / 2);
    for j in by / 2..by / 2 + cs {
        u[j * cw + bx / 2..j * cw + bx / 2 + cs].fill(70);
        v[j * cw + bx / 2..j * cw + bx / 2 + cs].fill(180);
    }
    if noisy {
        // Oyun görüntüsü gibi zor içerik: her karede kayan, değişen doku.
        let mut x = n as u32 * 2654435761 | 1;
        for (j, row) in y.chunks_exact_mut(w).enumerate().skip(h / 6) {
            let sh = (n as usize * 7 + j / 24 * 31) % 251;
            for (i, v) in row.iter_mut().enumerate() {
                if i % 8 == 0 {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                }
                *v = v.wrapping_add((((i + sh) / 6 * 37 ^ j / 6 * 91) % 61) as u8).wrapping_add((x >> (i % 8 * 3) & 15) as u8);
            }
        }
    }
    for b in 0..16 {
        let on = (n >> b) & 1 == 1;
        for j in 0..CODE_BLOCK {
            let at = j * w + b * CODE_BLOCK;
            y[at..at + CODE_BLOCK].fill(if on { 235 } else { 16 });
        }
    }
    for j in 0..CODE_BLOCK / 2 {
        u[j * cw..j * cw + 8 * CODE_BLOCK].fill(128);
        v[j * cw..j * cw + 8 * CODE_BLOCK].fill(128);
    }
}

fn synth(ctl: Arc<Ctl>, sinks: Arc<Sinks>, native: (u32, u32, u32), cam: bool) {
    let mut enc: Option<(Encoder, EncCfg)> = None;
    let mut n = 0u64;
    let mut next = Instant::now();
    let (mut y, mut u, mut v) = (vec![], vec![], vec![]);
    let mut phase = 0f32;
    let raw = std::env::var_os("TELSIZ_HAM").is_some();
    let noisy = std::env::var_os("TELSIZ_ZOR").is_some();
    while !ctl.stop.load(Ordering::Relaxed) {
        let cfg = *ctl.cfg.lock();
        let (w, h, fps) = cfg.map_or((640, 360, native.2.min(30)), |c| (c.w, c.h, c.fps));
        next += Duration::from_secs_f64(1.0 / fps as f64);
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
        if Instant::now() > next + Duration::from_millis(200) {
            next = Instant::now();
        }
        if let Some(a) = &sinks.audio {
            let cnt = 48_000 / fps as usize;
            let mut b = Vec::with_capacity(cnt * 2);
            for _ in 0..cnt {
                phase = (phase + 440.0 / 48_000.0).fract();
                let s = (phase * std::f32::consts::TAU).sin() * 0.2;
                b.extend([s, s]);
            }
            a(&b);
        }
        let on = ctl.active.load(Ordering::Relaxed);
        if !on && sinks.preview.is_none() {
            continue;
        }
        if raw && let Some(c) = cfg.filter(|_| on) {
            // Kodlayıcı yerine hedef hızda rastgele bayt: hattı 4K 60 yüküyle sına.
            let key = ctl.key.swap(false, Ordering::Relaxed);
            let len = (c.bps / 8 / c.fps) as usize * if key { 6 } else { 1 };
            let mut d = vec![0xA5u8; len.max(16)];
            d[..3].copy_from_slice(b"HAM");
            d[3..11].copy_from_slice(&n.to_le_bytes());
            n += 1;
            (sinks.frame)(Encoded { key, data: d.into(), codec: Codec::H264, w, h, ts_us: now_us() });
            continue;
        }
        let (wu, hu) = (w as usize, h as usize);
        y.resize(wu * hu, 0);
        u.resize(wu * hu / 4, 0);
        v.resize(wu * hu / 4, 0);
        draw(&mut y, &mut u, &mut v, wu, hu, n, cam, noisy);
        let ts = now_us();
        if let Some(p) = &sinks.preview {
            p.set_now(to_nv12(&y, &u, &v, (wu, wu / 2), wu, hu));
        }
        let Some(cfg) = cfg.filter(|_| on) else { continue };
        let stale = enc.as_ref().is_none_or(|(_, c)| {
            (c.w, c.h, c.fps) != (cfg.w, cfg.h, cfg.fps) || (c.bps as f64 / cfg.bps as f64 - 1.0).abs() > 0.2
        });
        if stale {
            let ec = EncoderConfig::new()
                .bitrate(BitRate::from_bps(cfg.bps))
                .max_frame_rate(FrameRate::from_hz(cfg.fps as f32))
                .rate_control_mode(RateControlMode::Bitrate)
                .usage_type(UsageType::CameraVideoRealTime)
                .skip_frames(true)
                .intra_frame_period(IntraFramePeriod::from_num_frames(0));
            match Encoder::with_api_config(OpenH264API::from_source(), ec) {
                Ok(e) => enc = Some((e, cfg)),
                Err(e) => {
                    (sinks.ended)(format!("kodlayıcı açılamadı: {e}"));
                    return;
                }
            }
        }
        let Some((e, _)) = enc.as_mut() else { continue };
        if ctl.key.swap(false, Ordering::Relaxed) {
            e.force_intra_frame();
        }
        let src = YUVSlices::new((&y, &u, &v), (wu, hu), (wu, wu / 2, wu / 2));
        match e.encode(&src) {
            Ok(bs) => {
                let data = bs.to_vec();
                if !data.is_empty() {
                    let key = matches!(bs.frame_type(), FrameType::IDR | FrameType::I);
                    (sinks.frame)(Encoded { key, data: data.into(), codec: Codec::H264, w, h, ts_us: ts });
                }
            }
            Err(e) => log::warn!("kodlanamadı: {e}"),
        }
        n += 1;
    }
}

fn to_nv12(y: &[u8], u: &[u8], v: &[u8], st: (usize, usize), w: usize, h: usize) -> VideoFrame {
    let mut yo = Vec::with_capacity(w * h);
    for r in y.chunks(st.0).take(h) {
        yo.extend_from_slice(&r[..w]);
    }
    let mut uv = Vec::with_capacity(w * h / 2);
    for (a, b) in u.chunks(st.1).zip(v.chunks(st.1)).take(h / 2) {
        for (a, b) in a[..w / 2].iter().zip(&b[..w / 2]) {
            uv.extend([*a, *b]);
        }
    }
    VideoFrame { w: w as u32, h: h as u32, planes: Arc::new(OwnedNv12 { y: yo, uv, stride: w }) }
}

struct Soft(openh264::decoder::Decoder, (u32, u32));

impl Decoder for Soft {
    fn decode(
        &mut self,
        codec: Codec,
        data: &[u8],
        key: bool,
        ts: u64,
        out: &mut dyn FnMut(VideoFrame, u64),
    ) -> Result<()> {
        if codec != Codec::H264 {
            bail!("HEVC çözülemiyor");
        }
        if data.starts_with(b"HAM") {
            let _ = key;
            out(VideoFrame { w: self.1.0, h: self.1.1, planes: Arc::new(OwnedNv12 { y: vec![], uv: vec![], stride: 0 }) }, ts);
            return Ok(());
        }
        if let Some(d) = self.0.decode(data)? {
            let (w, h) = d.dimensions();
            let (sy, su, _) = d.strides();
            out(to_nv12(d.y(), d.u(), d.v(), (sy, su), w, h), ts);
        }
        Ok(())
    }
}

pub fn new_decoder() -> Result<Box<dyn Decoder>> {
    Ok(Box::new(Soft(openh264::decoder::Decoder::new()?, (2, 2))))
}
