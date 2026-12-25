//! AVFoundation kamera.

use std::{
    sync::{Arc, mpsc},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::{
    AllocAnyThread, DefinedClass, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, Bool, ProtocolObject},
};
use objc2_av_foundation::*;
use objc2_core_foundation::CFString;
use objc2_core_media::{CMSampleBuffer, CMVideoFormatDescriptionGetDimensions};
use objc2_core_video::{kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange};
use objc2_foundation::{NSDictionary, NSNumber, NSObject, NSObjectProtocol, NSString};

use super::{Buf, encode::Encoder};
use crate::video::{EncCfg, Sinks, Source};

struct Ivars {
    enc: Arc<Encoder>,
    sinks: Arc<Sinks>,
}

define_class!(
    // SAFETY: NSObject'in alt sınıfı, özel bir kuralı yok.
    #[unsafe(super(NSObject))]
    #[name = "TelsizKameraAlici"]
    #[ivars = Ivars]
    struct Sink;

    unsafe impl NSObjectProtocol for Sink {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for Sink {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn output(&self, _o: &AVCaptureOutput, sb: &CMSampleBuffer, _c: &AVCaptureConnection) {
            let Some(b) = (unsafe { sb.image_buffer() }) else { return };
            let b = Buf(b);
            if let Some(p) = &self.ivars().sinks.preview {
                p.set_now(b.frame());
            }
            self.ivars().enc.push(b);
        }
    }
);

fn video() -> Result<&'static AVMediaType> {
    unsafe { AVMediaTypeVideo }.context("AVFoundation yok")
}

#[allow(deprecated)]
fn devices() -> Vec<Retained<AVCaptureDevice>> {
    let Ok(v) = video() else { return vec![] };
    // Yeni API her kamera türünü tek tek istiyor; bu hepsini (iPhone, USB) veriyor.
    unsafe { AVCaptureDevice::devicesWithMediaType(v) }.iter().collect()
}

pub fn list_cameras() -> Vec<(String, String)> {
    devices().iter().map(|d| unsafe { (d.uniqueID().to_string(), d.localizedName().to_string()) }).collect()
}

fn permission() -> Result<()> {
    let v = video()?;
    let st = unsafe { AVCaptureDevice::authorizationStatusForMediaType(v) };
    if st == AVAuthorizationStatus::Authorized {
        return Ok(());
    }
    if st == AVAuthorizationStatus::NotDetermined {
        let (tx, rx) = mpsc::channel();
        let b = RcBlock::new(move |ok: Bool| {
            let _ = tx.send(ok.as_bool());
        });
        unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(v, &b) };
        if rx.recv_timeout(Duration::from_secs(120)).unwrap_or(false) {
            return Ok(());
        }
    }
    bail!("Kamera izni gerekiyor. Sistem Ayarları > Gizlilik ve Güvenlik > Kamera'dan Telsiz'i aç.")
}

pub struct CameraSource {
    ses: Retained<AVCaptureSession>,
    _sink: Retained<Sink>,
    _q: DispatchRetained<DispatchQueue>,
    enc: Arc<Encoder>,
    native: (u32, u32, u32),
}
// SAFETY: AVCaptureSession başlat/durdur herhangi bir iş parçacığından çağrılabilir.
unsafe impl Send for CameraSource {}

impl CameraSource {
    pub fn open(id: Option<&str>, sinks: Arc<Sinks>) -> Result<Self> {
        permission()?;
        unsafe {
            let dev = id
                .and_then(|i| devices().into_iter().find(|d| d.uniqueID().to_string() == i))
                .or_else(|| AVCaptureDevice::defaultDeviceWithMediaType(video().ok()?))
                .context("Kamera bulunamadı")?;
            let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&dev)
                .map_err(|e| anyhow!("Kamera açılamadı: {}", e.localizedDescription()))?;
            let ses = AVCaptureSession::new();
            ses.beginConfiguration();
            if !ses.canAddInput(&input) {
                bail!("Kamera başka bir uygulamada kullanılıyor olabilir");
            }
            ses.addInput(&input);
            for p in [AVCaptureSessionPreset1920x1080, AVCaptureSessionPreset1280x720, AVCaptureSessionPresetHigh] {
                if ses.canSetSessionPreset(p) {
                    ses.setSessionPreset(p);
                    break;
                }
            }
            let enc = Encoder::new(sinks.clone());
            let sink = Sink::alloc().set_ivars(Ivars { enc: enc.clone(), sinks });
            let sink: Retained<Sink> = msg_send![super(sink), init];
            let out = AVCaptureVideoDataOutput::new();
            // CFString ile NSString aynı nesne (toll-free bridging).
            let k: &CFString = kCVPixelBufferPixelFormatTypeKey;
            let k: &NSString = &*(k as *const CFString).cast::<NSString>();
            let v = NSNumber::new_u32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            let set: Retained<NSDictionary<NSString, AnyObject>> =
                NSDictionary::from_slices(&[k], &[v.as_ref() as &AnyObject]);
            out.setVideoSettings(Some(&set));
            out.setAlwaysDiscardsLateVideoFrames(true);
            let q = DispatchQueue::new("app.telsiz.kamera", DispatchQueueAttr::SERIAL);
            out.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*sink)), Some(&q));
            if !ses.canAddOutput(&out) {
                bail!("Kamera görüntüsü alınamadı");
            }
            ses.addOutput(&out);
            ses.commitConfiguration();
            ses.startRunning();
            let dim = CMVideoFormatDescriptionGetDimensions(&dev.activeFormat().formatDescription());
            let (w, h) = (dim.width.max(0) as u32, dim.height.max(0) as u32);
            let native = if w >= 64 && h >= 64 { (w, h, 30) } else { (1280, 720, 30) };
            log::info!("kamera: {} {}x{}", dev.localizedName(), native.0, native.1);
            Ok(Self { ses, _sink: sink, _q: q, enc, native })
        }
    }
}

impl Source for CameraSource {
    fn native(&self) -> (u32, u32, u32) {
        self.native
    }
    fn configure(&mut self, c: &EncCfg) {
        self.enc.configure(c);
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

impl Drop for CameraSource {
    fn drop(&mut self) {
        // Yeşil kamera ışığı hemen sönsün.
        unsafe { self.ses.stopRunning() };
    }
}
