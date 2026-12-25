//! ScreenCaptureKit ile ekran, pencere ve bilgisayar sesi.

use std::{
    sync::{Arc, mpsc},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send, rc::Retained, runtime::ProtocolObject};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    CGDisplayCopyDisplayMode, CGDisplayMode, CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess,
    kCGColorSpaceSRGB,
};
use objc2_core_media::{CMBlockBuffer, CMSampleBuffer, CMTime};
use objc2_core_video::{kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::*;

use super::{Buf, encode::Encoder};
use crate::video::{EncCfg, Sinks, Source, Target, TargetInfo};

/// Apple nesneleri `Send` işaretli değil ama bunlar iş parçacığı güvenli.
struct Tx<T>(T);
unsafe impl<T> Send for Tx<T> {}

const DENIED: &str = "Ekran kaydı izni gerekiyor. Sistem Ayarları > Gizlilik ve Güvenlik > Ekran ve Sistem Sesi Kaydı'ndan Telsiz'i aç, sonra uygulamayı kapatıp yeniden aç.";

fn allowed() -> Result<()> {
    if CGPreflightScreenCaptureAccess() || CGRequestScreenCaptureAccess() {
        return Ok(());
    }
    bail!(DENIED)
}

fn content() -> Result<Retained<SCShareableContent>> {
    allowed()?;
    let (tx, rx) = mpsc::channel::<std::result::Result<Tx<Retained<SCShareableContent>>, String>>();
    let b = RcBlock::new(move |c: *mut SCShareableContent, e: *mut NSError| {
        let r = match unsafe { Retained::retain(c) } {
            Some(c) => Ok(Tx(c)),
            None => Err(unsafe { e.as_ref() }.map(|e| e.localizedDescription().to_string()).unwrap_or_default()),
        };
        let _ = tx.send(r);
    });
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(true, true, &b);
    }
    match rx.recv_timeout(Duration::from_secs(15)).context("ekran listesi alınamadı")? {
        Ok(c) => Ok(c.0),
        Err(e) => {
            log::warn!("ekran listesi: {e}");
            bail!(DENIED)
        }
    }
}

/// (piksel genişlik, yükseklik, Hz)
fn display_px(d: &SCDisplay) -> (u32, u32, u32) {
    let (w, h) = unsafe { (d.width() as u32, d.height() as u32) };
    let m = CGDisplayCopyDisplayMode(unsafe { d.displayID() });
    let (pw, ph) = (CGDisplayMode::pixel_width(m.as_deref()) as u32, CGDisplayMode::pixel_height(m.as_deref()) as u32);
    let hz = CGDisplayMode::refresh_rate(m.as_deref()).round() as u32;
    // Dahili ekranlar 0 bildirebiliyor.
    let hz = if hz == 0 { 60 } else { hz };
    if pw >= w && ph >= h { (pw, ph, hz) } else { (w, h, hz) }
}

pub fn list_screens() -> Result<Vec<TargetInfo>> {
    let c = content()?;
    let mut out = vec![];
    let ds = unsafe { c.displays() };
    let many = ds.len() > 1;
    for (i, d) in ds.iter().enumerate() {
        let (w, h, _) = display_px(&d);
        out.push(TargetInfo {
            target: Target::Display(unsafe { d.displayID() }),
            title: if many { format!("Ekran {}", i + 1) } else { "Tüm ekran".into() },
            detail: format!("{w} × {h}"),
        });
    }
    let me = std::process::id() as i32;
    for w in unsafe { c.windows() }.iter() {
        unsafe {
            let f = w.frame();
            // Menü çubuğu simgeleri, görünmez yardımcı pencereler, kendimiz
            if w.windowLayer() != 0 || f.size.width < 120.0 || f.size.height < 90.0 {
                continue;
            }
            let Some(app) = w.owningApplication() else { continue };
            if app.processID() == me {
                continue;
            }
            let name = app.applicationName().to_string();
            let title = w.title().map(|t| t.to_string()).unwrap_or_default();
            if title.is_empty() && name.is_empty() {
                continue;
            }
            out.push(TargetInfo {
                target: Target::Window(w.windowID()),
                title: if title.is_empty() { name.clone() } else { title },
                detail: name,
            });
        }
    }
    Ok(out)
}

struct Ivars {
    enc: Arc<Encoder>,
    sinks: Arc<Sinks>,
}

define_class!(
    // SAFETY: NSObject'in alt sınıfı, özel bir kuralı yok.
    #[unsafe(super(NSObject))]
    #[name = "TelsizEkranAlici"]
    #[ivars = Ivars]
    struct Sink;

    unsafe impl NSObjectProtocol for Sink {}

    unsafe impl SCStreamOutput for Sink {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn output(&self, _s: &SCStream, sb: &CMSampleBuffer, ty: SCStreamOutputType) {
            if ty == SCStreamOutputType::Screen {
                // Ekran değişmediyse örnek boş gelir.
                if let Some(b) = unsafe { sb.image_buffer() } {
                    self.ivars().enc.push(Buf(b));
                }
            } else if ty == SCStreamOutputType::Audio
                && let Some(f) = &self.ivars().sinks.audio
            {
                match unsafe { pcm(sb) } {
                    Ok(v) => f(&v),
                    Err(e) => {
                        static ONCE: std::sync::Once = std::sync::Once::new();
                        ONCE.call_once(|| log::warn!("bilgisayar sesi okunamadı: {e}"));
                    }
                }
            }
        }
    }

    unsafe impl SCStreamDelegate for Sink {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _s: &SCStream, e: &NSError) {
            log::info!("yakalama durdu: {} ({})", e.localizedDescription(), e.code());
            // -3817: kullanıcı menü çubuğundan durdurdu; hata değil.
            let why = if e.code() == -3817 { "" } else { "Ekran paylaşımı durdu" };
            (self.ivars().sinks.ended)(why.into());
        }
    }
);

/// SCK sesi kanal başına ayrı float düzlem verir; iç içe stereoya çevir.
unsafe fn pcm(sb: &CMSampleBuffer) -> Result<Vec<f32>> {
    #[repr(C)]
    struct List {
        n: u32,
        b: [AudioBuffer; 8],
    }
    unsafe {
        let mut l: List = std::mem::zeroed();
        let mut bb: *mut CMBlockBuffer = std::ptr::null_mut();
        // Liste boyunu tam vermezsek (fazlası bile) -12737 dönüyor; önce sor.
        let mut need = 0usize;
        sb.audio_buffer_list_with_retained_block_buffer(
            &mut need,
            std::ptr::null_mut(),
            0,
            None,
            None,
            0,
            std::ptr::null_mut(),
        );
        if need == 0 || need > size_of::<List>() {
            bail!("liste boyu {need}");
        }
        let r = sb.audio_buffer_list_with_retained_block_buffer(
            std::ptr::null_mut(),
            (&mut l as *mut List).cast::<AudioBufferList>(),
            need,
            None,
            None,
            0,
            &mut bb,
        );
        let _keep = std::ptr::NonNull::new(bb).map(|b| CFRetained::from_raw(b));
        if r != 0 || l.n == 0 {
            bail!("durum {r}, {} tampon", l.n);
        }
        let ch = |i: usize| {
            let b = &l.b[i];
            (!b.mData.is_null()).then(|| std::slice::from_raw_parts(b.mData.cast::<f32>(), b.mDataByteSize as usize / 4))
        };
        let a = ch(0).context("boş")?;
        if l.n == 1 {
            return Ok(match l.b[0].mNumberChannels {
                1 => a.iter().flat_map(|x| [*x, *x]).collect(),
                _ => a.to_vec(),
            });
        }
        let b = ch(1).context("boş")?;
        Ok(a.iter().zip(b).flat_map(|(x, y)| [*x, *y]).collect())
    }
}

pub struct ScreenSource {
    stream: Retained<SCStream>,
    cfg: Retained<SCStreamConfiguration>,
    sink: Retained<Sink>,
    enc: Arc<Encoder>,
    native: (u32, u32, u32),
    _q: DispatchRetained<DispatchQueue>,
}
// SAFETY: SCStream çağrıları iş parçacığı güvenli, yapıya tek görev erişiyor.
unsafe impl Send for ScreenSource {}

fn apply(c: &SCStreamConfiguration, w: u32, h: u32, fps: u32) {
    unsafe {
        c.setWidth(w as usize);
        c.setHeight(h as usize);
        // Tam 1/60 istersek ekranla yarışıp kare kaçırıyor; biraz pay bırak.
        c.setMinimumFrameInterval(CMTime::new(9, fps as i32 * 10));
    }
}

fn wait_done(f: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>)) -> Result<()> {
    let (tx, rx) = mpsc::channel::<Option<String>>();
    let b = RcBlock::new(move |e: *mut NSError| {
        let _ = tx.send(unsafe { e.as_ref() }.map(|e| e.localizedDescription().to_string()));
    });
    f(&b);
    match rx.recv_timeout(Duration::from_secs(15)).context("ekran paylaşımı yanıt vermedi")? {
        None => Ok(()),
        Some(e) => bail!("Ekran paylaşılamadı: {e}"),
    }
}

impl ScreenSource {
    pub fn open(t: &Target, sinks: Arc<Sinks>) -> Result<Self> {
        let c = content()?;
        let (filter, native) = unsafe {
            match t {
                Target::Display(id) => {
                    let ds = c.displays();
                    let d = ds.iter().find(|d| d.displayID() == *id).context("O ekran artık bağlı değil")?;
                    let me = std::process::id() as i32;
                    let mine: Vec<_> = c.applications().iter().filter(|a| a.processID() == me).collect();
                    // Kendi penceremizi dışarıda bırak: iç içe ayna olmasın.
                    let f = SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                        SCContentFilter::alloc(),
                        &d,
                        &NSArray::from_retained_slice(&mine),
                        &NSArray::new(),
                    );
                    (f, display_px(&d))
                }
                Target::Window(id) => {
                    let ws = c.windows();
                    let w = ws.iter().find(|w| w.windowID() == *id).context("O pencere kapanmış")?;
                    let f = w.frame();
                    let (cx, cy) = (f.origin.x + f.size.width / 2.0, f.origin.y + f.size.height / 2.0);
                    let ds = c.displays();
                    let d = ds.iter().find(|d| {
                        let r = d.frame();
                        cx >= r.origin.x && cx < r.origin.x + r.size.width && cy >= r.origin.y && cy < r.origin.y + r.size.height
                    });
                    let (k, hz) = d.map_or((2.0, 60), |d| {
                        let p = display_px(&d);
                        (p.0 as f64 / d.width().max(1) as f64, p.2)
                    });
                    let px = |v: f64| ((v * k / 2.0).round() as u32 * 2).max(2);
                    let n = (px(f.size.width), px(f.size.height), hz);
                    (SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &w), n)
                }
                _ => bail!("geçersiz kaynak"),
            }
        };
        let cfg = unsafe { SCStreamConfiguration::new() };
        let (w, h) = crate::video::fit(native.0, native.1, 3840 * 2160);
        apply(&cfg, w, h, native.2.min(60));
        unsafe {
            cfg.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            cfg.setColorMatrix(kCVImageBufferYCbCrMatrix_ITU_R_709_2);
            cfg.setColorSpaceName(kCGColorSpaceSRGB);
            cfg.setScalesToFit(true);
            cfg.setShowsCursor(true);
            cfg.setQueueDepth(6);
            if sinks.audio.is_some() {
                cfg.setCapturesAudio(true);
                // Karşının sesi bizim hoparlörden çıkıyor; geri gönderirsek yankı olur.
                cfg.setExcludesCurrentProcessAudio(true);
                cfg.setSampleRate(48_000);
                cfg.setChannelCount(2);
            }
        }
        let enc = Encoder::new(sinks.clone());
        let has_audio = sinks.audio.is_some();
        let sink = Sink::alloc().set_ivars(Ivars { enc: enc.clone(), sinks });
        let sink: Retained<Sink> = unsafe { msg_send![super(sink), init] };
        let q = DispatchQueue::new("app.telsiz.ekran", DispatchQueueAttr::SERIAL);
        let stream = unsafe {
            let s = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &cfg,
                Some(ProtocolObject::from_ref(&*sink)),
            );
            let out = ProtocolObject::from_ref(&*sink);
            s.addStreamOutput_type_sampleHandlerQueue_error(out, SCStreamOutputType::Screen, Some(&q))
                .map_err(|e| anyhow::anyhow!("{}", e.localizedDescription()))?;
            if has_audio {
                s.addStreamOutput_type_sampleHandlerQueue_error(out, SCStreamOutputType::Audio, Some(&q))
                    .map_err(|e| anyhow::anyhow!("{}", e.localizedDescription()))?;
            }
            s
        };
        wait_done(|b| unsafe { stream.startCaptureWithCompletionHandler(Some(b)) })?;
        Ok(Self { stream, cfg, sink, enc, native, _q: q })
    }
}

impl Source for ScreenSource {
    fn native(&self) -> (u32, u32, u32) {
        self.native
    }
    fn configure(&mut self, c: &EncCfg) {
        self.enc.configure(c);
        apply(&self.cfg, c.w, c.h, c.fps);
        unsafe { self.stream.updateConfiguration_completionHandler(&self.cfg, None) };
    }
    fn set_bitrate(&mut self, bps: u32) {
        self.enc.set_bitrate(bps);
    }
    fn set_active(&mut self, on: bool) {
        self.enc.set_active(on);
    }
    fn request_key(&self) {
        self.enc.request_key();
    }
}

impl Drop for ScreenSource {
    fn drop(&mut self) {
        // Akış nesnesi durana kadar yaşasın.
        let keep = Tx((self.stream.clone(), self.sink.clone()));
        let b = RcBlock::new(move |_e: *mut NSError| {
            let _ = &keep;
        });
        unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&b)) };
    }
}
