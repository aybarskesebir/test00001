//! BGRA → NV12 ve ölçekleme. Önce ekran kartının video işlemcisi, olmazsa işlemci.

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::RECT,
        Graphics::{
            Direct3D11::*,
            Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC},
        },
    },
    core::Interface,
};

/// Sıkı dizilmiş NV12 (satır adımı = genişlik)
pub struct Nv12Buf {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

pub struct GpuScaler {
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    ctx: ID3D11DeviceContext,
    en: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    out: ID3D11Texture2D,
    ov: ID3D11VideoProcessorOutputView,
    stage: ID3D11Texture2D,
    pub src: (u32, u32),
    pub dst: (u32, u32),
}

impl GpuScaler {
    pub fn new(dev: &ID3D11Device, ctx: &ID3D11DeviceContext, src: (u32, u32), dst: (u32, u32)) -> Result<Self> {
        unsafe {
            let vdev: ID3D11VideoDevice = dev.cast()?;
            let vctx: ID3D11VideoContext = ctx.cast()?;
            let r = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
            let cd = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: r,
                InputWidth: src.0,
                InputHeight: src.1,
                OutputFrameRate: r,
                OutputWidth: dst.0,
                OutputHeight: dst.1,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let en = vdev.CreateVideoProcessorEnumerator(&cd)?;
            let vp = vdev.CreateVideoProcessor(&en, 0)?;
            let tex = |bind: u32, usage, cpu: u32| -> Result<ID3D11Texture2D> {
                let d = D3D11_TEXTURE2D_DESC {
                    Width: dst.0,
                    Height: dst.1,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: usage,
                    BindFlags: bind,
                    CPUAccessFlags: cpu,
                    MiscFlags: 0,
                };
                let mut t = None;
                dev.CreateTexture2D(&d, None, Some(&mut t))?;
                t.context("doku yok")
            };
            let out = tex(D3D11_BIND_RENDER_TARGET.0 as u32, D3D11_USAGE_DEFAULT, 0)?;
            let stage = tex(0, D3D11_USAGE_STAGING, D3D11_CPU_ACCESS_READ.0 as u32)?;
            let od = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut ov = None;
            vdev.CreateVideoProcessorOutputView(&out, &en, &od, Some(&mut ov))?;
            let ov = ov.context("çıkış yok")?;
            // Giriş tam aralık RGB, çıkış BT.709 sınırlı aralık.
            let ics = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            let ocs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) };
            vctx.VideoProcessorSetStreamColorSpace(&vp, 0, &ics);
            vctx.VideoProcessorSetOutputColorSpace(&vp, &ocs);
            let all = RECT { left: 0, top: 0, right: src.0 as i32, bottom: src.1 as i32 };
            vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&all));
            Ok(Self { vdev, vctx, ctx: ctx.clone(), en, vp, out, ov, stage, src, dst })
        }
    }

    pub fn run(&self, tex: &ID3D11Texture2D) -> Result<Nv12Buf> {
        unsafe {
            let id = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
            };
            let mut iv = None;
            self.vdev.CreateVideoProcessorInputView(tex, &self.en, &id, Some(&mut iv))?;
            let mut st = D3D11_VIDEO_PROCESSOR_STREAM { Enable: true.into(), ..Default::default() };
            st.pInputSurface = std::mem::ManuallyDrop::new(iv);
            let r = self.vctx.VideoProcessorBlt(&self.vp, &self.ov, 0, std::slice::from_ref(&st));
            std::mem::ManuallyDrop::drop(&mut st.pInputSurface);
            r?;
            self.ctx.CopyResource(&self.stage, &self.out);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&self.stage, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let (w, h, p) = (self.dst.0 as usize, self.dst.1 as usize, m.RowPitch as usize);
            let mut data = Vec::with_capacity(w * h * 3 / 2);
            for j in 0..h + h / 2 {
                data.extend_from_slice(std::slice::from_raw_parts(m.pData.cast::<u8>().add(j * p), w));
            }
            self.ctx.Unmap(&self.stage, 0);
            Ok(Nv12Buf { w: self.dst.0, h: self.dst.1, data })
        }
    }
}

/// Yedek yol: ekran kartı video işlemcisi yoksa.
pub fn cpu(bgra: &[u8], stride: usize, src: (u32, u32), dst: (u32, u32)) -> Nv12Buf {
    let (sw, sh, w, h) = (src.0 as usize, src.1 as usize, dst.0 as usize, dst.1 as usize);
    let mut data = vec![0u8; w * h * 3 / 2];
    let (yp, uvp) = data.split_at_mut(w * h);
    let xs: Vec<usize> = (0..w).map(|x| ((x * 2 + 1) * sw / (w * 2)).min(sw - 1) * 4).collect();
    let row = |j: usize| {
        let s = ((j * 2 + 1) * sh / (h * 2)).min(sh - 1) * stride;
        &bgra[s..s + sw * 4]
    };
    for (j, out) in yp.chunks_exact_mut(w).enumerate() {
        let r = row(j);
        for (o, &x) in out.iter_mut().zip(&xs) {
            let (b, g, rr) = (r[x] as u32, r[x + 1] as u32, r[x + 2] as u32);
            *o = (16 + ((47 * rr + 157 * g + 16 * b + 128) >> 8)) as u8;
        }
    }
    for (j, out) in uvp.chunks_exact_mut(w).enumerate() {
        let r = row(j * 2);
        for (o, x) in out.chunks_exact_mut(2).zip(xs.chunks_exact(2)) {
            let p = |k: usize| (r[x[0] + k] as i32 + r[x[1] + k] as i32) / 2;
            let (b, g, rr) = (p(0), p(1), p(2));
            o[0] = (128 + ((-26 * rr - 86 * g + 112 * b + 128) >> 8)) as u8;
            o[1] = (128 + ((112 * rr - 102 * g - 10 * b + 128) >> 8)) as u8;
        }
    }
    Nv12Buf { w: dst.0, h: dst.1, data }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_colors() {
        let px = |c: [u8; 4]| cpu(&c.repeat(16), 16, (4, 4), (4, 4));
        let w = px([255, 255, 255, 255]);
        assert!((w.data[0] as i32 - 235).abs() <= 1 && (w.data[16] as i32 - 128).abs() <= 1);
        let k = px([0, 0, 0, 255]);
        assert_eq!(k.data[0], 16);
        let red = px([0, 0, 255, 255]);
        assert!((red.data[0] as i32 - 63).abs() <= 2 && red.data[17] > 230);
        let half = cpu(&[9u8; 64 * 4 * 32], 256, (64, 32), (32, 16));
        assert_eq!(half.data.len(), 32 * 16 * 3 / 2);
    }
}
