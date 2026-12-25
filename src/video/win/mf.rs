//! Media Foundation kodlayıcı ve çözücü.

use std::{
    mem::ManuallyDrop,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use parking_lot::Mutex;
use windows::{
    Win32::{
        Foundation::E_NOTIMPL,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0},
            Direct3D10::ID3D10Multithread,
            Direct3D11::*,
        },
        Media::MediaFoundation::*,
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree},
            Variant::VARIANT,
        },
    },
    core::{GUID, Interface},
};

use super::convert::Nv12Buf;
use crate::{
    proto::Codec,
    video::{Decoder, EncCfg, Encoded, Nv12, OwnedNv12, Sinks, VideoFrame, annexb, now_us},
};

pub fn init() {
    // Her iş parçacığı COM'a kendisi katılır; MF bir kez açılır.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        if let Err(e) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) } {
            log::error!("Media Foundation açılamadı: {e}");
        }
    });
}

fn subtype(c: Codec) -> GUID {
    match c {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
    }
}

fn find(cat: GUID, flags: MFT_ENUM_FLAG, inp: GUID, out: GUID) -> Vec<IMFActivate> {
    init();
    let i = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: inp };
    let o = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: out };
    let mut p: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut n = 0u32;
    unsafe {
        if MFTEnumEx(cat, flags, Some(&i), Some(&o), &mut p, &mut n).is_err() || p.is_null() {
            return vec![];
        }
        let v = (0..n as usize).filter_map(|k| (*p.add(k)).take()).collect();
        CoTaskMemFree(Some(p.cast()));
        v
    }
}

fn hw_encoders(c: Codec) -> Vec<IMFActivate> {
    find(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, MFVideoFormat_NV12, subtype(c))
}

pub fn can_encode_hevc() -> bool {
    static R: OnceLock<bool> = OnceLock::new();
    *R.get_or_init(|| std::thread::spawn(|| !hw_encoders(Codec::Hevc).is_empty()).join().unwrap_or(false))
}

/// Windows'ta HEVC çözücü çoğu makinede ayrı bir mağaza eklentisi.
pub fn can_decode_hevc() -> bool {
    static R: OnceLock<bool> = OnceLock::new();
    *R.get_or_init(|| {
        std::thread::spawn(|| {
            !find(
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                MFVideoFormat_HEVC,
                MFVideoFormat_NV12,
            )
            .is_empty()
        })
        .join()
        .unwrap_or(false)
    })
}

fn pair(a: u32, b: u32) -> u64 {
    (a as u64) << 32 | b as u64
}

fn video_type(sub: GUID, w: u32, h: u32, fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &sub)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pair(w, h))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(t)
    }
}

fn sample(data: &[u8], ts_us: u64, dur_us: u64) -> Result<IMFSample> {
    unsafe {
        let b = MFCreateMemoryBuffer(data.len() as u32)?;
        let mut p = std::ptr::null_mut();
        b.Lock(&mut p, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
        b.Unlock()?;
        b.SetCurrentLength(data.len() as u32)?;
        let s = MFCreateSample()?;
        s.AddBuffer(&b)?;
        s.SetSampleTime(ts_us as i64 * 10)?;
        s.SetSampleDuration(dur_us as i64 * 10)?;
        Ok(s)
    }
}

/// Çıkış al. `None` = daha girdi lazım.
fn pull(t: &IMFTransform) -> windows::core::Result<Option<IMFSample>> {
    unsafe {
        let info = t.GetOutputStreamInfo(0)?;
        let own = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 != 0;
        let s = if own {
            None
        } else {
            let s = MFCreateSample()?;
            s.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(1 << 16))?)?;
            Some(s)
        };
        let mut o = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(s), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
        let mut st = 0;
        let r = t.ProcessOutput(0, &mut o, &mut st);
        let s = ManuallyDrop::take(&mut o[0].pSample);
        ManuallyDrop::drop(&mut o[0].pEvents);
        match r {
            Ok(()) => Ok(s),
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(e) => Err(e),
        }
    }
}

fn bytes(s: &IMFSample) -> Result<Vec<u8>> {
    unsafe {
        let b = s.ConvertToContiguousBuffer()?;
        let (mut p, mut n) = (std::ptr::null_mut(), 0u32);
        b.Lock(&mut p, None, Some(&mut n))?;
        let v = std::slice::from_raw_parts(p, n as usize).to_vec();
        b.Unlock()?;
        Ok(v)
    }
}

struct Enc {
    t: IMFTransform,
    ev: Option<IMFMediaEventGenerator>,
    api: Option<ICodecAPI>,
    cfg: EncCfg,
    credit: u32,
    ready: u32,
}

impl Enc {
    fn new(cfg: EncCfg) -> Result<Self> {
        let mut list = hw_encoders(cfg.codec);
        list.extend(find(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            MFVideoFormat_NV12,
            subtype(cfg.codec),
        ));
        let mut last = anyhow::anyhow!("görüntü kodlayıcı bulunamadı");
        for a in list {
            match Self::open(&a, cfg) {
                Ok(e) => return Ok(e),
                Err(e) => {
                    log::info!("kodlayıcı atlandı: {e:#}");
                    last = e;
                }
            }
        }
        Err(last)
    }

    fn open(a: &IMFActivate, cfg: EncCfg) -> Result<Self> {
        unsafe {
            let t: IMFTransform = a.ActivateObject()?;
            let mut hw = false;
            if let Ok(at) = t.GetAttributes() {
                hw = at.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 1;
                if hw {
                    at.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                }
                let _ = at.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let api: Option<ICodecAPI> = t.cast().ok();
            let set = |k: &GUID, v: VARIANT| {
                if let Some(a) = &api {
                    let _ = a.SetValue(k, &v);
                }
            };
            // Tipten önce de sonra da kabul eden sürücüler var; ikisinde de dene.
            let tune = || {
                set(&CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32));
                set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(cfg.bps));
                set(&CODECAPI_AVLowLatencyMode, VARIANT::from(true));
                set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32));
                set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from(100_000u32));
            };
            tune();
            let o = video_type(subtype(cfg.codec), cfg.w, cfg.h, cfg.fps)?;
            o.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bps)?;
            let prof = match cfg.codec {
                Codec::H264 => eAVEncH264VProfile_High.0,
                Codec::Hevc => eAVEncH265VProfile_Main_420_8.0,
            };
            o.SetUINT32(&MF_MT_MPEG2_PROFILE, prof as u32)?;
            t.SetOutputType(0, &o, 0).context("çıkış biçimi")?;
            let i = video_type(MFVideoFormat_NV12, cfg.w, cfg.h, cfg.fps)?;
            i.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            i.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            t.SetInputType(0, &i, 0).context("giriş biçimi")?;
            tune();
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let ev = if hw { Some(t.cast()?) } else { None };
            log::info!("Windows kodlayıcı: {} {}x{}", if hw { "donanım" } else { "yazılım" }, cfg.w, cfg.h);
            Ok(Self { t, ev, api, cfg, credit: 0, ready: 0 })
        }
    }

    fn set_bitrate(&mut self, bps: u32) {
        self.cfg.bps = bps;
        if let Some(a) = &self.api {
            unsafe {
                let _ = a.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bps));
            }
        }
    }

    /// Donanım kodlayıcı olayla çalışır: "girdi ver", "çıktı hazır".
    fn events(&mut self) -> Result<()> {
        let Some(g) = &self.ev else { return Ok(()) };
        loop {
            match unsafe { g.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => match MF_EVENT_TYPE(unsafe { e.GetType()? } as i32) {
                    METransformNeedInput => self.credit += 1,
                    METransformHaveOutput => self.ready += 1,
                    _ => {}
                },
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn take(&mut self, out: &mut dyn FnMut(Vec<u8>, u64)) -> Result<()> {
        loop {
            if self.ev.is_some() {
                self.events()?;
                if self.ready == 0 {
                    return Ok(());
                }
                self.ready -= 1;
            }
            match pull(&self.t) {
                Ok(Some(s)) => {
                    let ts = unsafe { s.GetSampleTime() }.unwrap_or(0) as u64 / 10;
                    out(bytes(&s)?, ts);
                }
                Ok(None) => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => unsafe {
                    let t = self.t.GetOutputAvailableType(0, 0)?;
                    self.t.SetOutputType(0, &t, 0)?;
                },
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn header(&self) -> Vec<u8> {
        unsafe {
            let Ok(t) = self.t.GetOutputCurrentType(0) else { return vec![] };
            let n = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).unwrap_or(0);
            let mut b = vec![0u8; n as usize];
            if n == 0 || t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut b, None).is_err() {
                return vec![];
            }
            b
        }
    }

    fn encode(&mut self, f: &Nv12Buf, ts: u64, key: bool, out: &mut dyn FnMut(Vec<u8>, u64)) -> Result<()> {
        if key && let Some(a) = &self.api {
            unsafe {
                let _ = a.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
            }
        }
        let t0 = Instant::now();
        while self.ev.is_some() && self.credit == 0 {
            self.take(out)?;
            if self.credit > 0 {
                break;
            }
            if t0.elapsed() > Duration::from_millis(500) {
                bail!("kodlayıcı yanıt vermiyor");
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.credit = self.credit.saturating_sub(1);
        let s = sample(&f.data, ts, 1_000_000 / self.cfg.fps.max(1) as u64)?;
        unsafe { self.t.ProcessInput(0, &s, 0)? };
        // Sonucu bir sonraki kareye bırakmayıp hemen gönder: 16 ms kazanç.
        let limit = Duration::from_millis(12);
        let t1 = Instant::now();
        loop {
            let mut got = false;
            self.take(&mut |d, t| {
                got = true;
                out(d, t)
            })?;
            if got || self.ev.is_none() || t1.elapsed() > limit {
                return Ok(());
            }
            std::thread::sleep(Duration::from_micros(700));
        }
    }
}

enum Msg {
    Frame(Nv12Buf),
    Wake,
}

struct Shared {
    want: Option<EncCfg>,
    active: bool,
    key: bool,
}

/// Kendi iş parçacığında çalışan kodlayıcı; yakalama ona kare atar.
pub struct Encoder {
    tx: Sender<Msg>,
    st: Arc<Mutex<Shared>>,
}

impl Encoder {
    pub fn new(sinks: Arc<Sinks>) -> Self {
        let (tx, rx) = bounded(2);
        let st = Arc::new(Mutex::new(Shared { want: None, active: false, key: false }));
        let s = st.clone();
        let _ = std::thread::Builder::new().name("telsiz-kodlayici".into()).spawn(move || run(rx, s, sinks));
        Self { tx, st }
    }
    pub fn configure(&self, c: &EncCfg) {
        self.st.lock().want = Some(*c);
        let _ = self.tx.try_send(Msg::Wake);
    }
    pub fn set_bitrate(&self, bps: u32) {
        if let Some(c) = &mut self.st.lock().want {
            c.bps = bps;
        }
    }
    pub fn set_active(&self, on: bool) {
        let mut s = self.st.lock();
        s.active = on;
        s.key = true;
        drop(s);
        let _ = self.tx.try_send(Msg::Wake);
    }
    pub fn request_key(&self) {
        self.st.lock().key = true;
        let _ = self.tx.try_send(Msg::Wake);
    }
    /// Yakalama bu boyutta kare hazırlasın; izleyen yoksa `None`.
    pub fn wanted(&self) -> Option<EncCfg> {
        let s = self.st.lock();
        s.want.filter(|_| s.active)
    }
    pub fn push(&self, f: Nv12Buf) {
        // Kodlayıcı yetişemiyorsa kareyi atla, biriktirme.
        let _ = self.tx.try_send(Msg::Frame(f));
    }
}

fn run(rx: Receiver<Msg>, st: Arc<Mutex<Shared>>, sinks: Arc<Sinks>) {
    init();
    let mut enc: Option<Enc> = None;
    let mut last: Option<Nv12Buf> = None;
    let mut last_at = Instant::now();
    let mut last_ts = 0u64;
    let mut polish = 0;
    let mut fails = 0;
    loop {
        let mut fresh = false;
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(Msg::Frame(f)) => {
                last = Some(f);
                fresh = true;
                polish = 0;
            }
            Ok(Msg::Wake) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let (want, active, key) = {
            let s = st.lock();
            (s.want, s.active, s.key)
        };
        let Some(cfg) = want.filter(|_| active) else {
            enc = None;
            continue;
        };
        let Some(f) = last.as_ref().filter(|f| (f.w, f.h) == (cfg.w, cfg.h)) else { continue };
        let idle = last_at.elapsed().as_millis();
        // Mac'teki ile aynı: ekran durunca netleştir, istenince anahtar kare ver.
        if !fresh && !((key && idle > 30) || (idle > 90 && polish < 14) || idle > 1000) {
            continue;
        }
        if !fresh {
            polish += 1;
        }
        last_at = Instant::now();
        let same = enc.as_ref().is_some_and(|e| (e.cfg.w, e.cfg.h, e.cfg.fps, e.cfg.codec) == (cfg.w, cfg.h, cfg.fps, cfg.codec));
        let mut key = key;
        if !same {
            enc = None;
            match Enc::new(cfg) {
                Ok(e) => {
                    enc = Some(e);
                    key = true;
                }
                Err(e) => {
                    fails += 1;
                    log::error!("{e:#}");
                    if fails == 3 {
                        (sinks.ended)("Görüntü kodlayıcı açılamadı. Ekran kartı sürücünü güncellemeyi dene.".into());
                    }
                    std::thread::sleep(Duration::from_millis(300));
                    continue;
                }
            }
        }
        let Some(e) = enc.as_mut() else { continue };
        if e.cfg.bps != cfg.bps {
            e.set_bitrate(cfg.bps);
        }
        if key {
            st.lock().key = false;
        }
        let ts = now_us().max(last_ts + 1);
        last_ts = ts;
        let head = if key { e.header() } else { vec![] };
        let r = e.encode(f, ts, key, &mut |mut d, ts| {
            let k = annexb::has_key(cfg.codec, &d);
            if k && !annexb::nals(&d).iter().any(|n| annexb::kind(cfg.codec, n) == annexb::Nal::Sps) {
                let mut x = head.clone();
                x.extend_from_slice(&d);
                d = x;
            }
            (sinks.frame)(Encoded { key: k, data: d.into(), codec: cfg.codec, w: cfg.w, h: cfg.h, ts_us: ts });
        });
        if let Err(e) = r {
            log::warn!("kodlama: {e:#}");
            enc = None;
            st.lock().key = true;
        }
    }
}

struct Dxva {
    man: IMFDXGIDeviceManager,
    _dev: ID3D11Device,
}

fn dxva() -> Result<Dxva> {
    unsafe {
        let mut d = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut d),
            None,
            None,
        )?;
        let dev = d.context("ekran kartı yok")?;
        let mt: ID3D10Multithread = dev.cast()?;
        let _ = mt.SetMultithreadProtected(true);
        let (mut tok, mut man) = (0, None);
        MFCreateDXGIDeviceManager(&mut tok, &mut man)?;
        let man = man.context("aygıt yöneticisi yok")?;
        man.ResetDevice(&dev, tok)?;
        Ok(Dxva { man, _dev: dev })
    }
}

pub struct MfDecoder {
    t: Option<(IMFTransform, Codec)>,
    gpu: Option<Dxva>,
    /// (görünen genişlik, yükseklik, bellekteki yükseklik)
    size: (u32, u32, u32),
}

impl MfDecoder {
    pub fn new() -> Result<Self> {
        init();
        let gpu = dxva().map_err(|e| log::info!("donanım çözücü yok, yazılımla çözülecek: {e:#}")).ok();
        Ok(Self { t: None, gpu, size: (0, 0, 0) })
    }

    fn open(&mut self, codec: Codec) -> Result<()> {
        let list = find(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            subtype(codec),
            MFVideoFormat_NV12,
        );
        let a = list.first().context("bu bilgisayarda gerekli çözücü yok")?;
        unsafe {
            let t: IMFTransform = a.ActivateObject()?;
            if let Ok(at) = t.GetAttributes() {
                let _ = at.SetUINT32(&CODECAPI_AVLowLatencyMode, 1);
                if at.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 1
                    && let Some(g) = &self.gpu
                {
                    let r = t.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, g.man.as_raw() as usize);
                    log::info!("donanım çözücü: {}", if r.is_ok() { "açık" } else { "kapalı" });
                }
            }
            let i = MFCreateMediaType()?;
            i.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            i.SetGUID(&MF_MT_SUBTYPE, &subtype(codec))?;
            t.SetInputType(0, &i, 0).context("yayın biçimi")?;
            self.t = Some((t, codec));
            self.negotiate()?;
            if let Some((t, _)) = &self.t {
                t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            }
        }
        Ok(())
    }

    fn negotiate(&mut self) -> Result<()> {
        let Some((t, _)) = &self.t else { return Ok(()) };
        unsafe {
            for k in 0.. {
                let o = match t.GetOutputAvailableType(0, k) {
                    Ok(o) => o,
                    // Bazı çözücüler ilk kareyi görmeden biçim söylemez.
                    Err(e) if e.code() == MF_E_TRANSFORM_TYPE_NOT_SET || e.code() == E_NOTIMPL => return Ok(()),
                    Err(e) => return Err(e.into()),
                };
                if o.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                    continue;
                }
                t.SetOutputType(0, &o, 0)?;
                let s = o.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                let (w, h) = ((s >> 32) as u32, s as u32);
                let mut ap = [0u8; size_of::<MFVideoArea>()];
                self.size = (w, h, h);
                if o.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut ap, None).is_ok() {
                    let a: MFVideoArea = std::ptr::read_unaligned(ap.as_ptr().cast());
                    if a.Area.cx > 0 && a.Area.cy > 0 {
                        self.size = (a.Area.cx as u32, a.Area.cy as u32, h);
                    }
                }
                return Ok(());
            }
        }
        Ok(())
    }

    fn frame(&self, s: &IMFSample) -> Result<VideoFrame> {
        unsafe {
            let b = s.GetBufferByIndex(0)?;
            let (w, h, ah) = self.size;
            let (wu, hu, ahu) = (w as usize, h as usize, ah as usize);
            let cp = |p: *const u8, st: usize| {
                let plane = |off: usize, rows: usize| {
                    let mut v = Vec::with_capacity(wu * rows);
                    for j in 0..rows {
                        v.extend_from_slice(std::slice::from_raw_parts(p.add(off + j * st), wu));
                    }
                    v
                };
                OwnedNv12 { y: plane(0, hu), uv: plane(st * ahu, hu / 2), stride: wu }
            };
            let o = if let Ok(b2) = b.cast::<IMF2DBuffer>() {
                let (mut p, mut st) = (std::ptr::null_mut(), 0i32);
                b2.Lock2D(&mut p, &mut st)?;
                let o = cp(p, st.unsigned_abs() as usize);
                b2.Unlock2D()?;
                o
            } else {
                let (mut p, mut n) = (std::ptr::null_mut(), 0u32);
                b.Lock(&mut p, None, Some(&mut n))?;
                let st = n as usize * 2 / 3 / ahu.max(1);
                let ok = st >= wu;
                let o = if ok { Some(cp(p, st)) } else { None };
                b.Unlock()?;
                o.context("kare boyutu tutmuyor")?
            };
            let planes: Arc<dyn Nv12> = Arc::new(o);
            Ok(VideoFrame { w, h, planes })
        }
    }
}

impl Decoder for MfDecoder {
    fn decode(&mut self, codec: Codec, data: &[u8], key: bool, ts: u64, out: &mut dyn FnMut(VideoFrame, u64)) -> Result<()> {
        if self.t.as_ref().is_none_or(|t| t.1 != codec) {
            if !key {
                bail!("başlık henüz gelmedi");
            }
            self.open(codec)?;
        }
        let s = sample(data, ts, 16_667)?;
        let mut fed = false;
        for _ in 0..32 {
            let Some((t, _)) = self.t.clone() else { break };
            if !fed {
                match unsafe { t.ProcessInput(0, &s, 0) } {
                    Ok(()) => fed = true,
                    Err(e) if e.code() == MF_E_NOTACCEPTING => {}
                    Err(e) => {
                        self.t = None;
                        return Err(e.into());
                    }
                }
            }
            match pull(&t) {
                Ok(Some(x)) => {
                    let ts = unsafe { x.GetSampleTime() }.map_or(ts, |t| t as u64 / 10);
                    if self.size.0 > 0 {
                        out(self.frame(&x)?, ts);
                    }
                }
                Ok(None) if fed => return Ok(()),
                Ok(None) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.negotiate()?,
                Err(e) => {
                    self.t = None;
                    return Err(e.into());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mf_roundtrip() {
        let (w, h) = (1280u32, 720u32);
        let got = Arc::new(Mutex::new(Vec::<Encoded>::new()));
        let g = got.clone();
        let sinks = Arc::new(Sinks {
            frame: Box::new(move |e| g.lock().push(e)),
            preview: None,
            audio: None,
            ended: Box::new(|e| panic!("{e}")),
        });
        let e = Encoder::new(sinks);
        e.configure(&EncCfg { codec: Codec::H264, w, h, fps: 30, bps: 6_000_000 });
        e.set_active(true);
        // Yavaş makinede kare atlanabilir; süreye değil çıkan kareye bak.
        let t0 = Instant::now();
        let mut n = 0u32;
        while got.lock().len() < 40 && t0.elapsed() < Duration::from_secs(40) {
            n += 1;
            let mut d = vec![128u8; (w * h * 3 / 2) as usize];
            for j in 0..h {
                for i in 0..w {
                    d[(j * w + i) as usize] = if j / 16 == n % 45 { 230 } else if i < w / 2 { 60 } else { 180 };
                }
            }
            e.push(Nv12Buf { w, h, data: d });
            std::thread::sleep(Duration::from_millis(34));
        }
        let before = got.lock().len();
        println!("{before} kare {:.1} sn'de", t0.elapsed().as_secs_f32());
        e.request_key();
        let t0 = Instant::now();
        while !got.lock().iter().skip(before).any(|x| x.key) && t0.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let v = std::mem::take(&mut *got.lock());
        println!("{} kare, {} anahtar", v.len(), v.iter().filter(|x| x.key).count());
        assert!(v.len() > 25 && v[0].key);
        assert!(v[before..].iter().any(|x| x.key), "istenince anahtar gelmedi");
        let mut d = MfDecoder::new().unwrap();
        let (mut n, mut last) = (0, None);
        for x in &v {
            d.decode(x.codec, &x.data, x.key, x.ts_us, &mut |f, _| {
                n += 1;
                last = Some(f);
            })
            .unwrap();
        }
        println!("çözülen {n}");
        assert!(n + 4 >= v.len());
        let f = last.unwrap();
        assert_eq!((f.w, f.h), (w, h));
        f.planes.with(&mut |y, st, _, _| {
            let at = |x: u32| y[(h / 4) as usize * st + x as usize] as i32;
            assert!((at(w / 4) - 60).abs() < 14 && (at(w * 3 / 4) - 180).abs() < 14);
        });
    }
}
