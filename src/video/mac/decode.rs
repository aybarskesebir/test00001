//! VideoToolbox çözücü.

use std::{ffi::c_void, ptr::NonNull};

use anyhow::{Result, bail};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime,
    CMVideoFormatDescriptionCreateFromH264ParameterSets, CMVideoFormatDescriptionCreateFromHEVCParameterSets,
    kCMBlockBufferAssureMemoryNowFlag, kCMTimeInvalid,
};
use objc2_core_video::{
    CVImageBuffer, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::*;

use super::{Buf, dict, num, yes};
use crate::{
    proto::Codec,
    video::{
        Decoder, VideoFrame,
        annexb::{self, Nal},
    },
};

type OutQ = Vec<(std::result::Result<Buf, i32>, u64)>;

struct Session {
    vt: CFRetained<VTDecompressionSession>,
    fmt: CFRetained<CMFormatDescription>,
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            self.vt.wait_for_asynchronous_frames();
            self.vt.invalidate();
        }
    }
}

pub struct VtDecoder {
    ses: Option<Session>,
    sets: Vec<Vec<u8>>,
    codec: Option<Codec>,
    out: Box<OutQ>,
}

unsafe extern "C-unwind" fn on_decoded(
    ctx: *mut c_void,
    ts: *mut c_void,
    status: i32,
    _f: VTDecodeInfoFlags,
    img: *mut CVImageBuffer,
    _pts: CMTime,
    _dur: CMTime,
) {
    // Eşzamanlı çözme: bu çağrı `decode_frame` dönmeden, aynı sırada gelir.
    let q = unsafe { &mut *(ctx as *mut OutQ) };
    match NonNull::new(img) {
        Some(p) if status == 0 => q.push((Ok(Buf(unsafe { CFRetained::retain(p) })), ts as usize as u64)),
        _ => q.push((Err(status), 0)),
    }
}

impl VtDecoder {
    pub fn new() -> Self {
        Self { ses: None, sets: vec![], codec: None, out: Box::default() }
    }

    fn open(&mut self, codec: Codec, sets: Vec<Vec<u8>>) -> Result<()> {
        self.ses = None;
        unsafe {
            let ptr: Vec<NonNull<u8>> = sets.iter().map(|s| NonNull::from(&s[0])).collect();
            let len: Vec<usize> = sets.iter().map(|s| s.len()).collect();
            let mut f: *const CMFormatDescription = std::ptr::null();
            let (p, l) = (NonNull::from(&ptr[0]), NonNull::from(&len[0]));
            let r = match codec {
                Codec::H264 => {
                    CMVideoFormatDescriptionCreateFromH264ParameterSets(None, sets.len(), p, l, 4, NonNull::from(&mut f))
                }
                Codec::Hevc => CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    None,
                    sets.len(),
                    p,
                    l,
                    4,
                    None,
                    NonNull::from(&mut f),
                ),
            };
            let Some(f) = NonNull::new(f.cast_mut()).filter(|_| r == 0) else { bail!("yayın başlığı okunamadı ({r})") };
            let fmt = CFRetained::from_raw(f);
            let empty = dict(&[]);
            let attrs = dict(&[
                (kCVPixelBufferPixelFormatTypeKey, &num(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32)),
                (kCVPixelBufferIOSurfacePropertiesKey, &empty),
                (kCVPixelBufferMetalCompatibilityKey, yes()),
            ]);
            let cb = VTDecompressionOutputCallbackRecord {
                decompressionOutputCallback: Some(on_decoded),
                decompressionOutputRefCon: (&mut *self.out as *mut OutQ).cast(),
            };
            let mut s: *mut VTDecompressionSession = std::ptr::null_mut();
            let r = VTDecompressionSession::create(None, &fmt, None, Some(attrs.as_opaque()), &cb, NonNull::from(&mut s));
            let Some(s) = NonNull::new(s).filter(|_| r == 0) else { bail!("çözücü açılamadı ({r})") };
            let vt = CFRetained::from_raw(s);
            VTSessionSetProperty((*vt).as_ref(), kVTDecompressionPropertyKey_RealTime, Some(yes()));
            self.ses = Some(Session { vt, fmt });
        }
        self.sets = sets;
        self.codec = Some(codec);
        Ok(())
    }
}

impl Decoder for VtDecoder {
    fn decode(
        &mut self,
        codec: Codec,
        data: &[u8],
        key: bool,
        ts: u64,
        out: &mut dyn FnMut(VideoFrame, u64),
    ) -> Result<()> {
        let nals = annexb::nals(data);
        if key {
            let sets: Vec<Vec<u8>> = nals
                .iter()
                .filter(|n| matches!(annexb::kind(codec, n), Nal::Vps | Nal::Sps | Nal::Pps))
                .map(|n| n.to_vec())
                .collect();
            let need = if codec == Codec::Hevc { 3 } else { 2 };
            if sets.len() >= need && (self.ses.is_none() || self.codec != Some(codec) || self.sets != sets) {
                self.open(codec, sets)?;
            }
        }
        let Some(ses) = &self.ses else { bail!("başlık henüz gelmedi") };
        let mut avcc = Vec::with_capacity(data.len() + 16);
        for n in &nals {
            if !matches!(annexb::kind(codec, n), Nal::Vps | Nal::Sps | Nal::Pps) {
                avcc.extend_from_slice(&(n.len() as u32).to_be_bytes());
                avcc.extend_from_slice(n);
            }
        }
        if avcc.is_empty() {
            return Ok(());
        }
        let r = unsafe {
            let mut bb: *mut CMBlockBuffer = std::ptr::null_mut();
            let r = CMBlockBuffer::create_with_memory_block(
                None,
                std::ptr::null_mut(),
                avcc.len(),
                None,
                std::ptr::null(),
                0,
                avcc.len(),
                kCMBlockBufferAssureMemoryNowFlag,
                NonNull::from(&mut bb),
            );
            let Some(bb) = NonNull::new(bb).filter(|_| r == 0) else { bail!("bellek ayrılamadı ({r})") };
            let bb = CFRetained::from_raw(bb);
            CMBlockBuffer::replace_data_bytes(NonNull::from(&avcc[0]).cast(), &bb, 0, avcc.len());
            let t = CMSampleTimingInfo {
                duration: kCMTimeInvalid,
                presentationTimeStamp: CMTime::new(ts as i64, 1_000_000),
                decodeTimeStamp: kCMTimeInvalid,
            };
            let n = avcc.len();
            let mut sb: *mut CMSampleBuffer = std::ptr::null_mut();
            let r = CMSampleBuffer::create_ready(None, Some(&bb), Some(&ses.fmt), 1, 1, &t, 1, &n, NonNull::from(&mut sb));
            let Some(sb) = NonNull::new(sb).filter(|_| r == 0) else { bail!("örnek oluşturulamadı ({r})") };
            let sb = CFRetained::from_raw(sb);
            // Bayrak yok = eşzamanlı; çağrı dönünce kare hazır.
            ses.vt.decode_frame(&sb, VTDecodeFrameFlags(0), ts as usize as *mut c_void, std::ptr::null_mut())
        };
        let mut bad = r;
        for (f, ts) in self.out.drain(..) {
            match f {
                Ok(b) => out(b.frame(), ts),
                Err(e) => bad = e,
            }
        }
        if bad != 0 {
            self.ses = None;
            bail!("VideoToolbox {bad}");
        }
        Ok(())
    }
}
