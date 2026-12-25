//! Media Foundation kamera.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::{Media::MediaFoundation::*, System::Com::CoTaskMemFree};

use super::{
    convert::Nv12Buf,
    mf::{Encoder, init},
};
use crate::video::{EncCfg, OwnedNv12, Sinks, Source, VideoFrame};

fn devices() -> Vec<(String, String, IMFActivate)> {
    init();
    unsafe {
        let mut a = None;
        if MFCreateAttributes(&mut a, 1).is_err() {
            return vec![];
        }
        let Some(a) = a else { return vec![] };
        let _ = a.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID);
        let (mut p, mut n): (*mut Option<IMFActivate>, u32) = (std::ptr::null_mut(), 0);
        if MFEnumDeviceSources(&a, &mut p, &mut n).is_err() || p.is_null() {
            return vec![];
        }
        let text = |d: &IMFActivate, k: &windows::core::GUID| {
            let (mut s, mut l) = (windows::core::PWSTR::null(), 0);
            if d.GetAllocatedString(k, &mut s, &mut l).is_err() {
                return String::new();
            }
            let t = s.to_string().unwrap_or_default();
            CoTaskMemFree(Some(s.0.cast()));
            t
        };
        let v = (0..n as usize)
            .filter_map(|i| (*p.add(i)).take())
            .map(|d| {
                (
                    text(&d, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK),
                    text(&d, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME),
                    d,
                )
            })
            .collect();
        CoTaskMemFree(Some(p.cast()));
        v
    }
}

pub fn list_cameras() -> Vec<(String, String)> {
    std::thread::spawn(|| devices().into_iter().map(|d| (d.0, d.1)).collect()).join().unwrap_or_default()
}

pub struct CameraSource {
    enc: Arc<Encoder>,
    native: (u32, u32, u32),
    stop: Arc<AtomicBool>,
}

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// 1080p'ye kadar en iyi biçimi seçip NV12'ye çevirten okuyucu
fn reader(id: Option<&str>) -> Result<(IMFSourceReader, u32, u32)> {
    let mut ds = devices();
    let i = id.and_then(|i| ds.iter().position(|d| d.0 == i)).unwrap_or(0);
    if ds.is_empty() {
        bail!("Kamera bulunamadı");
    }
    let d = ds.swap_remove(i).2;
    unsafe {
        let src: IMFMediaSource = d.ActivateObject().context("Kamera açılamadı. İzinleri ve başka uygulamaları kontrol et")?;
        let mut a = None;
        MFCreateAttributes(&mut a, 2)?;
        let a = a.context("ayar yok")?;
        a.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        a.SetUINT32(&MF_LOW_LATENCY, 1)?;
        let r = MFCreateSourceReaderFromMediaSource(&src, &a)?;
        let mut best: Option<(u64, IMFMediaType, u32, u32)> = None;
        for k in 0..400 {
            let Ok(t) = r.GetNativeMediaType(STREAM, k) else { break };
            let s = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let (w, h) = ((s >> 32) as u32, s as u32);
            let f = t.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0);
            let fps = (f >> 32) as f64 / (f as u32).max(1) as f64;
            if h > 1080 || w == 0 || fps < 23.0 {
                continue;
            }
            let score = w as u64 * h as u64 * 100 + (fps.min(31.0) as u64);
            if best.as_ref().is_none_or(|b| score > b.0) {
                best = Some((score, t, w, h));
            }
        }
        let (_, t, w, h) = best.context("Kamera uygun bir görüntü vermiyor")?;
        r.SetCurrentMediaType(STREAM, None, &t)?;
        let o = MFCreateMediaType()?;
        o.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        o.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        r.SetCurrentMediaType(STREAM, None, &o).context("Kamera görüntüsü dönüştürülemedi")?;
        Ok((r, w & !1, h & !1))
    }
}

fn shrink(y: &[u8], uv: &[u8], (sw, sh): (usize, usize), (w, h): (usize, usize)) -> Vec<u8> {
    if (sw, sh) == (w, h) {
        return [y, uv].concat();
    }
    let mut o = Vec::with_capacity(w * h * 3 / 2);
    for j in 0..h {
        let r = &y[(j * sh / h) * sw..][..sw];
        o.extend((0..w).map(|i| r[i * sw / w]));
    }
    for j in 0..h / 2 {
        let r = &uv[(j * sh / h).min(sh / 2 - 1) * sw..][..sw];
        for i in 0..w / 2 {
            let k = (i * sw / w).min(sw / 2 - 1) * 2;
            o.extend([r[k], r[k + 1]]);
        }
    }
    o
}

impl CameraSource {
    pub fn open(id: Option<String>, sinks: Arc<Sinks>) -> Result<Self> {
        let enc = Arc::new(Encoder::new(sinks.clone()));
        let stop = Arc::new(AtomicBool::new(false));
        let (e, s) = (enc.clone(), stop.clone());
        let (tx, rx) = mpsc::channel::<Result<(u32, u32), String>>();
        std::thread::Builder::new().name("telsiz-kamera".into()).spawn(move || {
            init();
            let (r, w, h) = match reader(id.as_deref()) {
                Ok(x) => x,
                Err(e) => {
                    let _ = tx.send(Err(format!("{e:#}")));
                    return;
                }
            };
            let _ = tx.send(Ok((w, h)));
            while !s.load(Ordering::Relaxed) {
                match grab(&r, w, h) {
                    Ok(Some(f)) => {
                        if let Some(c) = e.wanted() {
                            let d = shrink(&f.y, &f.uv, (w as usize, h as usize), (c.w as usize, c.h as usize));
                            e.push(Nv12Buf { w: c.w, h: c.h, data: d });
                        }
                        if let Some(p) = &sinks.preview {
                            p.set_now(VideoFrame { w, h, planes: Arc::new(f) });
                        }
                    }
                    Ok(None) => {}
                    Err(x) => {
                        log::warn!("kamera: {x:#}");
                        (sinks.ended)("Kamera bağlantısı kesildi".into());
                        return;
                    }
                }
            }
        })?;
        let (w, h) = rx.recv_timeout(Duration::from_secs(12)).context("Kamera yanıt vermedi")?.map_err(|e| anyhow!(e))?;
        Ok(Self { enc, native: (w, h, 30), stop })
    }
}

fn grab(r: &IMFSourceReader, w: u32, h: u32) -> Result<Option<OwnedNv12>> {
    unsafe {
        let (mut fl, mut s) = (0u32, None);
        r.ReadSample(STREAM, 0, None, Some(&mut fl), None, Some(&mut s))?;
        if fl & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) as u32 != 0 {
            bail!("akış bitti");
        }
        let Some(s) = s else { return Ok(None) };
        let b = s.ConvertToContiguousBuffer()?;
        let (mut p, mut n) = (std::ptr::null_mut(), 0u32);
        b.Lock(&mut p, None, Some(&mut n))?;
        let (wu, hu, n) = (w as usize, h as usize, n as usize);
        let d = std::slice::from_raw_parts(p, n);
        // Yükseklik 16'nın katına yuvarlanmış gelebilir.
        let rows = (n * 2 / 3 / wu).max(hu);
        let o = (n >= rows * wu + hu / 2 * wu).then(|| OwnedNv12 {
            y: d[..wu * hu].to_vec(),
            uv: d[rows * wu..][..wu * hu / 2].to_vec(),
            stride: wu,
        });
        b.Unlock()?;
        Ok(o)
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
        self.stop.store(true, Ordering::Relaxed);
    }
}
