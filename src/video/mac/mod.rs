//! macOS arka ucu: ScreenCaptureKit + AVFoundation + VideoToolbox.
//! Kare ekrandan kodlayıcıya kadar ekran kartının belleğinde kalır.

mod camera;
mod capture;
mod decode;
mod encode;
pub mod metal;

use std::sync::Arc;

use anyhow::{Result, bail};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress,
};

use super::*;

pub use camera::list_cameras;
pub use capture::list_screens;

pub fn open(target: &Target, sinks: Arc<Sinks>) -> Result<Box<dyn Source>> {
    match target {
        Target::Display(_) | Target::Window(_) => Ok(Box::new(capture::ScreenSource::open(target, sinks)?)),
        Target::Camera(id) => Ok(Box::new(camera::CameraSource::open(id.as_deref(), sinks)?)),
        Target::Test { .. } => bail!("yalnız testlerde"),
    }
}

pub fn new_decoder() -> Result<Box<dyn Decoder>> {
    Ok(Box::new(decode::VtDecoder::new()))
}

pub fn can_decode_hevc() -> bool {
    // macOS 11'den beri yazılımla da olsa her Mac çözer.
    true
}

pub fn can_encode_hevc() -> bool {
    encode::hw_hevc()
}

/// Çekirdek Video tamponu; referans sayımı iş parçacıkları arası güvenli.
#[derive(Clone)]
pub struct Buf(pub CFRetained<CVPixelBuffer>);
// SAFETY: CVPixelBuffer'ın sahiplik sayacı atomik, içeriğini yalnız okuyoruz.
unsafe impl Send for Buf {}
unsafe impl Sync for Buf {}

impl Buf {
    pub fn size(&self) -> (u32, u32) {
        (CVPixelBufferGetWidth(&self.0) as u32, CVPixelBufferGetHeight(&self.0) as u32)
    }
    pub fn frame(&self) -> VideoFrame {
        let (w, h) = self.size();
        VideoFrame { w, h, planes: Arc::new(self.clone()) }
    }
}

impl Nv12 for Buf {
    fn with(&self, f: &mut dyn FnMut(&[u8], usize, &[u8], usize)) {
        let b = &*self.0;
        unsafe {
            if CVPixelBufferLockBaseAddress(b, CVPixelBufferLockFlags::ReadOnly) != 0 {
                return;
            }
            let p = |i: usize| {
                let ptr = CVPixelBufferGetBaseAddressOfPlane(b, i).cast::<u8>();
                let st = CVPixelBufferGetBytesPerRowOfPlane(b, i);
                let n = st * CVPixelBufferGetHeightOfPlane(b, i);
                (!ptr.is_null()).then(|| (std::slice::from_raw_parts(ptr, n), st))
            };
            if let (Some((y, ys)), Some((uv, us))) = (p(0), p(1)) {
                f(y, ys, uv, us);
            }
            CVPixelBufferUnlockBaseAddress(b, CVPixelBufferLockFlags::ReadOnly);
        }
    }
    fn pixel_buffer(&self) -> Option<&CVPixelBuffer> {
        Some(&self.0)
    }
}

/// CFDictionary kısayolu
fn dict(v: &[(&CFString, &CFType)]) -> CFRetained<CFDictionary<CFString, CFType>> {
    let k: Vec<&CFString> = v.iter().map(|x| x.0).collect();
    let o: Vec<&CFType> = v.iter().map(|x| x.1).collect();
    CFDictionary::from_slices(&k, &o)
}

fn num(v: i32) -> CFRetained<CFNumber> {
    CFNumber::new_i32(v)
}

fn yes() -> &'static CFBoolean {
    CFBoolean::new(true)
}

#[cfg(test)]
mod tests {
    use std::{ptr::NonNull, time::Duration};

    use objc2_core_video::{
        CVPixelBufferCreate, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    };
    use parking_lot::Mutex;

    use super::*;
    use crate::proto::Codec;

    /// Sol yarı koyu, sağ yarı açık; `n` ile kayan bir şerit.
    fn picture(w: usize, h: usize, n: usize) -> Buf {
        unsafe {
            let empty = dict(&[]);
            let a = dict(&[(kCVPixelBufferIOSurfacePropertiesKey, &empty)]);
            let mut p: *mut CVPixelBuffer = std::ptr::null_mut();
            let r = CVPixelBufferCreate(
                None,
                w,
                h,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                Some(a.as_opaque()),
                NonNull::from(&mut p),
            );
            assert_eq!(r, 0);
            let b = Buf(CFRetained::from_raw(NonNull::new(p).unwrap()));
            CVPixelBufferLockBaseAddress(&b.0, CVPixelBufferLockFlags(0));
            for pl in 0..2 {
                let ptr = CVPixelBufferGetBaseAddressOfPlane(&b.0, pl).cast::<u8>();
                let st = CVPixelBufferGetBytesPerRowOfPlane(&b.0, pl);
                for j in 0..CVPixelBufferGetHeightOfPlane(&b.0, pl) {
                    let row = std::slice::from_raw_parts_mut(ptr.add(j * st), w);
                    if pl == 1 {
                        row.fill(128);
                    } else {
                        for (i, x) in row.iter_mut().enumerate() {
                            *x = if i < w / 2 { 60 } else { 180 };
                        }
                        if j / 16 == n % (h / 16) {
                            row.fill(230);
                        }
                    }
                }
            }
            CVPixelBufferUnlockBaseAddress(&b.0, CVPixelBufferLockFlags(0));
            b
        }
    }

    fn roundtrip(codec: Codec, cap: (usize, usize), enc: (u32, u32)) {
        let got = Arc::new(Mutex::new(Vec::<Encoded>::new()));
        let g = got.clone();
        let sinks = Arc::new(Sinks {
            frame: Box::new(move |e| g.lock().push(e)),
            preview: None,
            audio: None,
            ended: Box::new(|e| panic!("{e}")),
        });
        let e = encode::Encoder::new(sinks);
        e.configure(&EncCfg { codec, w: enc.0, h: enc.1, fps: 60, bps: 12_000_000 });
        e.set_active(true);
        for n in 0..40 {
            e.push(picture(cap.0, cap.1, n));
            std::thread::sleep(Duration::from_millis(17));
        }
        let before = got.lock().len();
        assert!(before >= 25, "{codec:?}: yalnız {before} kare çıktı");
        // Ekran durdu: bekçi son kareyi netleştirmeli, istenince anahtar vermeli.
        e.request_key();
        std::thread::sleep(Duration::from_millis(500));
        let v = std::mem::take(&mut *got.lock());
        assert!(v.len() > before, "duran ekranda anahtar kare gelmedi");
        assert!(v[0].key && v[before..].iter().any(|x| x.key));
        assert!(v[1..before - 1].iter().filter(|x| x.key).count() < 3, "gereksiz anahtar kare");
        let mut d = decode::VtDecoder::new();
        let mut n = 0;
        let mut last = None;
        let t = std::time::Instant::now();
        for x in &v {
            d.decode(codec, &x.data, x.key, x.ts_us, &mut |f, ts| {
                assert_eq!(ts, x.ts_us);
                n += 1;
                last = Some(f);
            })
            .unwrap();
        }
        println!(
            "{codec:?} {}x{}: {} kare, çözme {:.1} ms/kare, ortalama {} KB",
            enc.0,
            enc.1,
            v.len(),
            t.elapsed().as_secs_f64() * 1000.0 / v.len() as f64,
            v.iter().map(|x| x.data.len()).sum::<usize>() / v.len() / 1024
        );
        assert_eq!(n, v.len(), "bazı kareler çözülmedi");
        let f = last.unwrap();
        assert_eq!((f.w, f.h), enc);
        f.planes.with(&mut |y, st, _, _| {
            let at = |x: u32, r: u32| y[(r as usize) * st + x as usize] as i32;
            // Şerit nerede olursa olsun en az biri şeritsiz satır.
            let l = at(enc.0 / 4, enc.1 / 4).min(at(enc.0 / 4, enc.1 / 2 + 40));
            let r = at(enc.0 * 3 / 4, enc.1 / 4).min(at(enc.0 * 3 / 4, enc.1 / 2 + 40));
            assert!((l - 60).abs() < 14 && (r - 180).abs() < 14, "renkler kaydı: {l} {r}");
        });
    }

    #[test]
    fn h264_roundtrip() {
        roundtrip(Codec::H264, (1280, 720), (1280, 720));
    }
    #[test]
    fn hevc_roundtrip() {
        roundtrip(Codec::Hevc, (1920, 1080), (1920, 1080));
    }
    #[test]
    fn scaling_roundtrip() {
        roundtrip(Codec::H264, (1920, 1080), (1280, 720));
    }
    #[test]
    fn screen_and_camera_lists_do_not_crash() {
        println!("kameralar: {:?}", list_cameras());
        println!("donanım HEVC: {}", can_encode_hevc());
        match list_screens() {
            Ok(v) => println!("ekranlar: {v:?}"),
            Err(e) => println!("ekran izni yok (CI'da normal): {e}"),
        }
    }

    /// Gerçek ekranı yakalayıp kodlar, çözer. Ekran izni yoksa atlar.
    #[test]
    fn real_screen_roundtrip() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let Ok(v) = list_screens() else {
            println!("ekran izni yok, atlandı");
            return;
        };
        let got = Arc::new(Mutex::new(Vec::<Encoded>::new()));
        let snd = Arc::new(Mutex::new((0usize, 0f32)));
        let (g, s2) = (got.clone(), snd.clone());
        let sinks = Arc::new(Sinks {
            frame: Box::new(move |e| g.lock().push(e)),
            preview: None,
            audio: Some(Box::new(move |b| {
                let peak = b.iter().fold(0f32, |a, x| a.max(x.abs()));
                let mut s = s2.lock();
                *s = (s.0 + b.len() / 2, s.1.max(peak));
            })),
            ended: Box::new(|e| println!("bitti: {e}")),
        });
        let mut s = open(&v[0].target, sinks).unwrap();
        println!("kaynak {:?}", s.native());
        // Çalan ses gerçekten yakalanıyor mu?
        let play = std::thread::spawn(|| {
            for _ in 0..4 {
                let _ = std::process::Command::new("afplay").arg("/System/Library/Sounds/Submarine.aiff").status();
            }
        });
        let (w, h, _) = s.native();
        s.configure(&EncCfg { codec: Codec::Hevc, w, h, fps: 60, bps: 8_000_000 });
        s.set_active(true);
        std::thread::sleep(Duration::from_secs(3));
        // Yayın sürerken boyut ve kodek değişimi
        s.configure(&EncCfg { codec: Codec::H264, w: 640, h: 480, fps: 30, bps: 2_000_000 });
        std::thread::sleep(Duration::from_secs(2));
        drop(s);
        let _ = play.join();
        let v = std::mem::take(&mut *got.lock());
        println!("ekran: {} kare, ses {:?} (örnek, tepe)", v.len(), snd.lock());
        assert!(v.len() > 5 && v[0].key);
        assert!(snd.lock().0 > 48_000, "bilgisayar sesi gelmedi");
        let mut d = decode::VtDecoder::new();
        let mut sizes = vec![];
        for x in &v {
            d.decode(x.codec, &x.data, x.key, x.ts_us, &mut |f, _| {
                if sizes.last() != Some(&(f.w, f.h)) {
                    sizes.push((f.w, f.h));
                }
            })
            .unwrap();
        }
        println!("çözülen boyutlar {sizes:?}");
        assert_eq!(sizes, vec![(w, h), (640, 480)]);
    }
}
