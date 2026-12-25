//! Görüntü: yakala, donanımda sıkıştır, gönder / al, çöz, ekrana ver.
//! Platforma özel kısım `Source` ve `Decoder` arkasında; gerisi ortak.

pub mod annexb;
pub mod receiver;
pub mod sender;

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
use mac as platform;
#[cfg(target_os = "macos")]
pub use mac::metal;

#[cfg(windows)]
mod win;
#[cfg(windows)]
use win as platform;

#[cfg(target_os = "linux")]
mod soft;
#[cfg(target_os = "linux")]
use soft as platform;

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use bytes::Bytes;
use parking_lot::Mutex;

use crate::proto::Codec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncCfg {
    pub codec: Codec,
    pub w: u32,
    pub h: u32,
    pub fps: u32,
    pub bps: u32,
}

pub struct Encoded {
    pub key: bool,
    /// Annex B; anahtar karelerde parametre setleri başta
    pub data: Bytes,
    pub codec: Codec,
    pub w: u32,
    pub h: u32,
    pub ts_us: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Display(u32),
    Window(u32),
    Camera(Option<String>),
    /// Hareketli deneme görüntüsü (kendi kendine testler için)
    Test { w: u32, h: u32, fps: u32 },
}

#[derive(Clone, Debug)]
pub struct TargetInfo {
    pub target: Target,
    pub title: String,
    pub detail: String,
}

type FrameFn = Box<dyn Fn(Encoded) + Send + Sync>;
type AudioFn = Box<dyn Fn(&[f32]) + Send + Sync>;
type EndFn = Box<dyn Fn(String) + Send + Sync>;

pub struct Sinks {
    pub frame: FrameFn,
    /// Kendi kamera önizlemen
    pub preview: Option<Arc<FrameSlot>>,
    /// Bilgisayarın sesi: 48 kHz stereo, iç içe
    pub audio: Option<AudioFn>,
    /// Kullanıcı sistem menüsünden durdurdu, pencere kapandı, kamera söküldü
    pub ended: EndFn,
}

pub trait Source: Send {
    /// Kaynağın gerçek piksel boyutu ve üst kare hızı
    fn native(&self) -> (u32, u32, u32);
    fn configure(&mut self, cfg: &EncCfg);
    fn set_bitrate(&mut self, bps: u32);
    /// İzleyen yokken sıkıştırma yapılmaz.
    fn set_active(&mut self, on: bool);
    fn request_key(&self);
}

pub trait Decoder {
    fn decode(
        &mut self,
        codec: Codec,
        data: &[u8],
        key: bool,
        ts_us: u64,
        out: &mut dyn FnMut(VideoFrame, u64),
    ) -> Result<()>;
}

pub fn open(target: &Target, sinks: Arc<Sinks>) -> Result<Box<dyn Source>> {
    platform::open(target, sinks)
}

pub fn new_decoder() -> Result<Box<dyn Decoder>> {
    platform::new_decoder()
}

pub fn list_screens() -> Result<Vec<TargetInfo>> {
    platform::list_screens()
}

pub fn list_cameras() -> Vec<(String, String)> {
    platform::list_cameras()
}

pub fn can_decode_hevc() -> bool {
    platform::can_decode_hevc()
}

pub fn can_encode_hevc() -> bool {
    platform::can_encode_hevc()
}

/// NV12 düzlemlerine erişim. Mac'te bu doğrudan ekran kartının yüzeyi, yani
/// arada fazladan 12 MB'lık kopya yok.
pub trait Nv12: Send + Sync {
    /// (parlaklık, satır adımı, renk, satır adımı)
    fn with(&self, f: &mut dyn FnMut(&[u8], usize, &[u8], usize));
    #[cfg(target_os = "macos")]
    fn pixel_buffer(&self) -> Option<&objc2_core_video::CVPixelBuffer> {
        None
    }
}

#[derive(Clone)]
pub struct VideoFrame {
    pub w: u32,
    pub h: u32,
    pub planes: Arc<dyn Nv12>,
}

pub struct OwnedNv12 {
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
    pub stride: usize,
}

impl Nv12 for OwnedNv12 {
    fn with(&self, f: &mut dyn FnMut(&[u8], usize, &[u8], usize)) {
        f(&self.y, self.stride, &self.uv, self.stride)
    }
}

/// Çözücü ile arayüz arasındaki kısa kuyruk. Kareler ağdan düzensiz gelir;
/// zaman damgasına göre birkaç on ms geciktirip eşit aralıkla gösteririz,
/// yoksa 60 fps bile takılıyormuş gibi görünür.
#[derive(Default)]
pub struct FrameSlot {
    inner: Mutex<Slot>,
    pub id: AtomicU64,
}

#[derive(Default)]
struct Slot {
    queue: VecDeque<(Instant, VideoFrame)>,
    current: Option<(u64, VideoFrame)>,
    /// (varış - damga) en küçük değeri: ağın en hızlı hali
    base: Option<(Instant, u64)>,
    delay: Duration,
    late: VecDeque<(Instant, Duration)>,
    shown: VecDeque<Instant>,
}

const QUEUE_MAX: usize = 4;

impl FrameSlot {
    pub fn push(&self, f: VideoFrame, ts_us: u64) {
        let now = Instant::now();
        let mut s = self.inner.lock();
        let (t0, ts0) = *s.base.get_or_insert((now, ts_us));
        let ideal = t0 + Duration::from_micros(ts_us.saturating_sub(ts0));
        let late = now.saturating_duration_since(ideal);
        if ideal > now || late > Duration::from_millis(400) {
            // Daha hızlı bir yol bulduk ya da kaynak durup yeniden başladı.
            s.base = Some((now, ts_us));
            s.late.clear();
        }
        s.late.push_back((now, late.min(Duration::from_millis(400))));
        while s.late.front().is_some_and(|x| now - x.0 > Duration::from_secs(4)) {
            s.late.pop_front();
        }
        // Son 4 saniyenin en kötüsüne yakın bir gecikme; üstü kabul edilemez.
        let mut l: Vec<_> = s.late.iter().map(|x| x.1).collect();
        let k = l.len().saturating_sub(1 + l.len() / 20);
        let p95 = *l.select_nth_unstable(k).1;
        let want = p95.clamp(Duration::from_millis(4), Duration::from_millis(60));
        s.delay = if want > s.delay { want } else { s.delay - (s.delay - want) / 60 };
        let (t0, ts0) = s.base.unwrap_or((now, ts_us));
        let at = t0 + Duration::from_micros(ts_us.saturating_sub(ts0)) + s.delay;
        s.queue.push_back((at, f));
        while s.queue.len() > QUEUE_MAX {
            s.queue.pop_front();
        }
    }

    /// Önizleme için: bekletmeden göster.
    pub fn set_now(&self, f: VideoFrame) {
        let mut s = self.inner.lock();
        s.queue.clear();
        s.queue.push_back((Instant::now(), f));
    }

    /// Şimdi gösterilecek kare ve bir sonrakine kalan süre.
    pub fn take(&self) -> (Option<(u64, VideoFrame)>, Option<Duration>) {
        let now = Instant::now();
        let mut s = self.inner.lock();
        let mut fresh = None;
        while s.queue.front().is_some_and(|x| x.0 <= now + Duration::from_millis(2)) {
            fresh = s.queue.pop_front().map(|x| x.1);
        }
        if let Some(f) = fresh {
            let id = self.id.fetch_add(1, Ordering::Relaxed) + 1;
            s.current = Some((id, f));
            s.shown.push_back(now);
        }
        while s.shown.front().is_some_and(|t| now - *t > Duration::from_secs(1)) {
            s.shown.pop_front();
        }
        let next = s.queue.front().map(|x| x.0.saturating_duration_since(now));
        (s.current.clone(), next)
    }

    pub fn fps(&self) -> usize {
        self.inner.lock().shown.len()
    }

    pub fn size(&self) -> Option<(u32, u32)> {
        self.inner.lock().current.as_ref().map(|c| (c.1.w, c.1.h))
    }

    pub fn clear(&self) {
        *self.inner.lock() = Slot::default();
    }
}

/// Uygulama içi saat; damgalar bundan.
pub fn now_us() -> u64 {
    use std::sync::OnceLock;
    static T: OnceLock<Instant> = OnceLock::new();
    T.get_or_init(Instant::now).elapsed().as_micros() as u64 + 1
}

/// Oranı bozmadan piksel bütçesine sığdır; kodlayıcılar çift sayı ister.
pub fn fit(w: u32, h: u32, max_px: u64) -> (u32, u32) {
    let (w, h) = (w.max(2), h.max(2));
    let k = (max_px as f64 / (w as u64 * h as u64) as f64).sqrt().min(1.0);
    let e = |v: u32| (((v as f64 * k) / 2.0).round() as u32 * 2).max(16);
    (e(w), e(h))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f() -> VideoFrame {
        VideoFrame { w: 2, h: 2, planes: Arc::new(OwnedNv12 { y: vec![0; 4], uv: vec![0; 2], stride: 2 }) }
    }

    #[test]
    fn fit_keeps_aspect() {
        assert_eq!(fit(3840, 2160, 3840 * 2160), (3840, 2160));
        assert_eq!(fit(5120, 2880, 3840 * 2160), (3840, 2160));
        assert_eq!(fit(1280, 720, 3840 * 2160), (1280, 720));
        let (w, h) = fit(3440, 1440, 1920 * 1080);
        assert!(w % 2 == 0 && h % 2 == 0 && (w as f64 / h as f64 - 3440.0 / 1440.0).abs() < 0.01);
    }

    #[test]
    fn slot_smooths_bursts() {
        let s = FrameSlot::default();
        // 60 fps kaynak, ağ kareleri üçer üçer getiriyor.
        let t0 = Instant::now();
        let mut shown = vec![];
        let mut sent = 0u64;
        while t0.elapsed() < Duration::from_millis(1500) {
            let due = t0.elapsed().as_micros() as u64 / 50_000 * 3;
            while sent < due {
                s.push(f(), 1 + sent * 16_667);
                sent += 1;
            }
            if let (Some((id, _)), _) = s.take()
                && shown.last().is_none_or(|x: &(u64, Instant)| x.0 != id)
            {
                shown.push((id, Instant::now()));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let tail: Vec<_> = shown.iter().filter(|x| x.1 - t0 > Duration::from_millis(500)).collect();
        let gaps: Vec<_> = tail.windows(2).map(|w| (w[1].1 - w[0].1).as_millis()).collect();
        let bad = gaps.iter().filter(|g| **g > 30).count();
        assert!(gaps.len() > 50, "{} kare", gaps.len());
        assert!(bad <= 2, "takılma: {gaps:?}");
    }
}
