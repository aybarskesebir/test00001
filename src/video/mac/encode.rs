//! VideoToolbox kodlayıcı.

use std::{ffi::c_void, ptr::NonNull, sync::Arc, time::Instant};

use anyhow::{Result, bail};
use objc2_core_foundation::{CFArray, CFBoolean, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMFormatDescription, CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex, kCMTimeInvalid, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferPoolCreatePixelBuffer, kCVImageBufferColorPrimaries_ITU_R_709_2,
    kCVImageBufferTransferFunction_ITU_R_709_2, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
    kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelBufferWidthKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::*;
use parking_lot::Mutex;

use super::{Buf, dict, num, yes};
use crate::{
    proto::Codec,
    video::{EncCfg, Encoded, Sinks, annexb, now_us},
};

struct Ctx {
    sinks: Arc<Sinks>,
    codec: Codec,
    w: u32,
    h: u32,
}

struct Session {
    vt: CFRetained<VTCompressionSession>,
    ctx: *mut Ctx,
    cfg: EncCfg,
}

// SAFETY: VTCompressionSession iş parçacığı güvenli; `ctx` yalnız kapanışta serbest bırakılır.
unsafe impl Send for Session {}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            self.vt.complete_frames(kCMTimeInvalid);
            self.vt.invalidate();
            // invalidate döndükten sonra geri çağrı gelmez.
            drop(Box::from_raw(self.ctx));
        }
    }
}

unsafe extern "C-unwind" fn on_encoded(
    ctx: *mut c_void,
    ts: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    if status != 0 || sample.is_null() || ctx.is_null() {
        if status != 0 {
            log::warn!("kodlayıcı hatası {status}");
        }
        return;
    }
    let (ctx, sample) = unsafe { (&*(ctx as *const Ctx), &*sample) };
    let Some(data) = (unsafe { annexb_of(sample, ctx.codec) }) else { return };
    let key = annexb::has_key(ctx.codec, &data);
    (ctx.sinks.frame)(Encoded {
        key,
        data: data.into(),
        codec: ctx.codec,
        w: ctx.w,
        h: ctx.h,
        ts_us: ts as usize as u64,
    });
}

unsafe fn param_sets(f: &CMFormatDescription, codec: Codec) -> (Vec<Vec<u8>>, usize) {
    let get = |i: usize| unsafe {
        let (mut p, mut n, mut cnt, mut len) = (std::ptr::null::<u8>(), 0usize, 0usize, 0i32);
        let r = match codec {
            Codec::H264 => CMVideoFormatDescriptionGetH264ParameterSetAtIndex(f, i, &mut p, &mut n, &mut cnt, &mut len),
            Codec::Hevc => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(f, i, &mut p, &mut n, &mut cnt, &mut len),
        };
        (r == 0 && !p.is_null()).then(|| (std::slice::from_raw_parts(p, n).to_vec(), cnt, len as usize))
    };
    let mut out = vec![];
    let mut len = 4;
    let mut total = 1;
    let mut i = 0;
    while i < total {
        let Some((p, cnt, l)) = get(i) else { break };
        out.push(p);
        total = cnt;
        len = l;
        i += 1;
    }
    (out, len)
}

unsafe fn annexb_of(s: &CMSampleBuffer, codec: Codec) -> Option<Vec<u8>> {
    unsafe {
        let bb = s.data_buffer()?;
        let n = bb.data_length();
        let mut raw = vec![0u8; n];
        if n == 0 || bb.copy_data_bytes(0, n, NonNull::new(raw.as_mut_ptr())?.cast()) != 0 {
            return None;
        }
        let (sets, len) = param_sets(&*s.format_description()?, codec);
        let mut body = Vec::with_capacity(n + 256);
        annexb::from_avcc(&raw, len, &mut body);
        if !annexb::has_key(codec, &body) {
            return Some(body);
        }
        let mut out = Vec::with_capacity(body.len() + 256);
        for p in sets {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&p);
        }
        out.extend_from_slice(&body);
        Some(out)
    }
}

fn codec_type(c: Codec) -> u32 {
    match c {
        Codec::H264 => kCMVideoCodecType_H264,
        Codec::Hevc => kCMVideoCodecType_HEVC,
    }
}

fn set(vt: &VTCompressionSession, k: &CFString, v: &CFType) {
    // Eski Mac'lerde bazı ayarlar yok; sorun değil.
    let r = unsafe { VTSessionSetProperty(vt.as_ref(), k, Some(v)) };
    if r != 0 {
        log::debug!("kodlayıcı ayarı {k}: {r}");
    }
}

fn set_rate(vt: &VTCompressionSession, bps: u32) {
    unsafe {
        set(vt, kVTCompressionPropertyKey_AverageBitRate, &num(bps as i32));
        // Yarım saniyede ortalamanın en çok 1.6 katı: ani sahne değişiminde
        // hat bir anda dolup ses takılmasın.
        let bytes = num((bps as f64 / 8.0 * 0.8) as i32);
        let secs = CFNumber::new_f64(0.5);
        let lim: CFRetained<CFArray<CFNumber>> = CFArray::from_objects(&[&*bytes, &*secs]);
        set(vt, kVTCompressionPropertyKey_DataRateLimits, lim.as_opaque());
    }
}

impl Session {
    fn new(cfg: EncCfg, sinks: Arc<Sinks>, hw_only: bool) -> Result<Self> {
        unsafe {
            let spec = if hw_only {
                dict(&[(kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder, yes())])
            } else {
                dict(&[(kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder, yes())])
            };
            let empty = dict(&[]);
            let attrs = dict(&[
                (kCVPixelBufferPixelFormatTypeKey, &num(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32)),
                (kCVPixelBufferWidthKey, &num(cfg.w as i32)),
                (kCVPixelBufferHeightKey, &num(cfg.h as i32)),
                (kCVPixelBufferIOSurfacePropertiesKey, &empty),
            ]);
            let ctx = Box::into_raw(Box::new(Ctx { sinks, codec: cfg.codec, w: cfg.w, h: cfg.h }));
            let mut out: *mut VTCompressionSession = std::ptr::null_mut();
            let r = VTCompressionSession::create(
                None,
                cfg.w as i32,
                cfg.h as i32,
                codec_type(cfg.codec),
                Some(spec.as_opaque()),
                Some(attrs.as_opaque()),
                None,
                Some(on_encoded),
                ctx.cast(),
                NonNull::from(&mut out),
            );
            let Some(p) = NonNull::new(out).filter(|_| r == 0) else {
                drop(Box::from_raw(ctx));
                bail!("görüntü kodlayıcı açılamadı ({r})");
            };
            let s = Session { vt: CFRetained::from_raw(p), ctx, cfg };
            let vt = &*s.vt;
            set(vt, kVTCompressionPropertyKey_RealTime, yes());
            set(vt, kVTCompressionPropertyKey_AllowFrameReordering, CFBoolean::new(false));
            set(vt, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, yes());
            set(vt, kVTCompressionPropertyKey_ExpectedFrameRate, &num(cfg.fps as i32));
            // Anahtar kare yalnız istenince (yeni izleyici, atlanan kare).
            set(vt, kVTCompressionPropertyKey_MaxKeyFrameInterval, &num(1_000_000));
            set(vt, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, &num(0));
            let prof = match cfg.codec {
                Codec::H264 => kVTProfileLevel_H264_High_AutoLevel,
                Codec::Hevc => kVTProfileLevel_HEVC_Main_AutoLevel,
            };
            set(vt, kVTCompressionPropertyKey_ProfileLevel, prof);
            set(vt, kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2);
            set(vt, kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2);
            set(vt, kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2);
            set_rate(vt, cfg.bps);
            vt.prepare_to_encode_frames();
            Ok(s)
        }
    }
}

/// Bu Mac HEVC'yi donanımda sıkıştırabiliyor mu? (2017 sonrası Intel ve tüm M serisi)
pub fn hw_hevc() -> bool {
    use std::sync::OnceLock;
    static R: OnceLock<bool> = OnceLock::new();
    *R.get_or_init(|| {
        let sinks = Arc::new(Sinks {
            frame: Box::new(|_| {}),
            preview: None,
            audio: None,
            ended: Box::new(|_| {}),
        });
        let cfg = EncCfg { codec: Codec::Hevc, w: 1920, h: 1080, fps: 60, bps: 8_000_000 };
        let ok = Session::new(cfg, sinks, true).is_ok();
        log::info!("donanım HEVC: {}", if ok { "var" } else { "yok, H.264 kullanılacak" });
        ok
    })
}

struct Scaler(CFRetained<VTPixelTransferSession>);
// SAFETY: yalnız kodlayıcının kilidi altında kullanılıyor.
unsafe impl Send for Scaler {}

pub struct Encoder {
    sinks: Arc<Sinks>,
    st: Mutex<St>,
}

struct St {
    want: Option<EncCfg>,
    ses: Option<Session>,
    scaler: Option<Scaler>,
    active: bool,
    key: bool,
    last: Option<Buf>,
    last_ts: u64,
    last_at: Instant,
    /// Ekran durunca son kareyi birkaç kez daha gönderip yazıları netleştir
    polish: u32,
    failed: u32,
}

impl Encoder {
    pub fn new(sinks: Arc<Sinks>) -> Arc<Self> {
        let e = Arc::new(Self {
            sinks,
            st: Mutex::new(St {
                want: None,
                ses: None,
                scaler: None,
                active: false,
                key: false,
                last: None,
                last_ts: 0,
                last_at: Instant::now(),
                polish: 0,
                failed: 0,
            }),
        });
        // Ekran hiç değişmezse sistem kare göndermez. Yeni izleyiciye anahtar
        // kare vermek ve bulanık kalan son kareyi netleştirmek bu bekçinin işi.
        let w = Arc::downgrade(&e);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(40));
                let Some(e) = w.upgrade() else { break };
                let mut s = e.st.lock();
                let idle = s.last_at.elapsed().as_millis();
                let again = s.active
                    && s.last.is_some()
                    && ((s.key && idle > 30) || (idle > 90 && s.polish < 14) || idle > 1000);
                if again && let Some(b) = s.last.clone() {
                    s.polish += 1;
                    e.run(&mut s, &b);
                }
            }
        });
        e
    }

    pub fn configure(&self, cfg: &EncCfg) {
        self.st.lock().want = Some(*cfg);
    }

    pub fn set_bitrate(&self, bps: u32) {
        let mut s = self.st.lock();
        if let Some(c) = &mut s.want {
            c.bps = bps;
        }
        if let Some(x) = &mut s.ses {
            x.cfg.bps = bps;
            set_rate(&x.vt, bps);
        }
    }

    pub fn set_active(&self, on: bool) {
        let mut s = self.st.lock();
        s.active = on;
        s.key = true;
        if !on {
            // İzleyen yok: kodlayıcının belleğini geri ver.
            s.ses = None;
        }
    }

    pub fn request_key(&self) {
        self.st.lock().key = true;
    }

    pub fn push(&self, b: Buf) {
        let mut s = self.st.lock();
        s.polish = 0;
        s.last = Some(b.clone());
        if s.active {
            // İstenen hızdan sık gelen kareleri ele (kamera, 120 Hz ekran).
            let fps = s.want.map_or(60, |c| c.fps) as u64;
            if now_us().saturating_sub(s.last_ts) * fps < 700_000 && !s.key {
                return;
            }
            self.run(&mut s, &b);
        }
    }

    fn run(&self, s: &mut St, b: &Buf) {
        let Some(cfg) = s.want else { return };
        s.last_at = Instant::now();
        let same = s.ses.as_ref().is_some_and(|x| (x.cfg.w, x.cfg.h, x.cfg.fps, x.cfg.codec) == (cfg.w, cfg.h, cfg.fps, cfg.codec));
        if !same {
            s.ses = None;
            match Session::new(cfg, self.sinks.clone(), false) {
                Ok(x) => {
                    s.ses = Some(x);
                    s.key = true;
                }
                Err(e) => {
                    s.failed += 1;
                    log::error!("{e:#}");
                    if s.failed == 3 {
                        (self.sinks.ended)("Görüntü kodlayıcı açılamadı".into());
                    }
                    return;
                }
            }
        }
        let Some(ses) = &s.ses else { return };
        let scaled = if b.size() == (cfg.w, cfg.h) { None } else { scale(&mut s.scaler, ses, b) };
        let src: &CVPixelBuffer = scaled.as_ref().map_or(&b.0, |x| &x.0);
        let ts = now_us().max(s.last_ts + 1);
        s.last_ts = ts;
        let key = std::mem::take(&mut s.key);
        unsafe {
            let opt = key.then(|| dict(&[(kVTEncodeFrameOptionKey_ForceKeyFrame, yes())]));
            let r = ses.vt.encode_frame(
                src,
                CMTime::new(ts as i64, 1_000_000),
                kCMTimeInvalid,
                opt.as_ref().map(|d| d.as_opaque()),
                ts as usize as *mut c_void,
                std::ptr::null_mut(),
            );
            if r != 0 {
                log::warn!("kare kodlanamadı ({r}), kodlayıcı yeniden açılıyor");
                s.ses = None;
                s.key = true;
            }
        }
    }
}

fn scale(keep: &mut Option<Scaler>, ses: &Session, b: &Buf) -> Option<Buf> {
    unsafe {
        if keep.is_none() {
            let mut p: *mut VTPixelTransferSession = std::ptr::null_mut();
            if VTPixelTransferSession::create(None, NonNull::from(&mut p)) != 0 {
                return None;
            }
            let x = CFRetained::from_raw(NonNull::new(p)?);
            VTSessionSetProperty((*x).as_ref(), kVTPixelTransferPropertyKey_ScalingMode, Some(kVTScalingMode_Letterbox));
            *keep = Some(Scaler(x));
        }
        let pool = ses.vt.pixel_buffer_pool()?;
        let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
        if CVPixelBufferPoolCreatePixelBuffer(None, &pool, NonNull::from(&mut out)) != 0 {
            return None;
        }
        let dst = Buf(CFRetained::from_raw(NonNull::new(out)?));
        let r = keep.as_ref()?.0.transfer_image(&b.0, &dst.0);
        (r == 0).then_some(dst)
    }
}
