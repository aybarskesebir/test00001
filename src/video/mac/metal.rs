//! Çözülen kareyi kopyalamadan Metal dokusuna sar.
//! 4K 60'ta bu saniyede ~750 MB'lık bellek trafiğini ortadan kaldırıyor.

use std::ptr::NonNull;

use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture, CVPixelBuffer, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferGetWidthOfPlane,
};
use objc2_metal::{MTLPixelFormat, MTLTextureType};
use wgpu::hal::{self, api::Metal};

pub struct Importer {
    cache: CFRetained<CVMetalTextureCache>,
}
// SAFETY: önbellek iş parçacığı güvenli; biz zaten yalnız çizimden kullanıyoruz.
unsafe impl Send for Importer {}
unsafe impl Sync for Importer {}

struct Keep(#[allow(dead_code)] CFRetained<CVMetalTexture>, #[allow(dead_code)] CFRetained<CVPixelBuffer>);
unsafe impl Send for Keep {}
unsafe impl Sync for Keep {}

impl Importer {
    pub fn new(d: &wgpu::Device) -> Option<Self> {
        unsafe {
            let h = d.as_hal::<Metal>()?;
            let mut c: *mut CVMetalTextureCache = std::ptr::null_mut();
            let r = CVMetalTextureCache::create(None, None, h.raw_device(), None, NonNull::from(&mut c));
            let c = NonNull::new(c).filter(|_| r == 0)?;
            Some(Self { cache: CFRetained::from_raw(c) })
        }
    }

    pub fn import(&self, d: &wgpu::Device, b: &CVPixelBuffer) -> Option<(wgpu::Texture, wgpu::Texture)> {
        let y = self.plane(d, b, 0, MTLPixelFormat::R8Unorm, wgpu::TextureFormat::R8Unorm)?;
        let c = self.plane(d, b, 1, MTLPixelFormat::RG8Unorm, wgpu::TextureFormat::Rg8Unorm)?;
        self.cache.flush(0);
        Some((y, c))
    }

    fn plane(
        &self,
        d: &wgpu::Device,
        b: &CVPixelBuffer,
        i: usize,
        mf: MTLPixelFormat,
        f: wgpu::TextureFormat,
    ) -> Option<wgpu::Texture> {
        unsafe {
            let (w, h) = (CVPixelBufferGetWidthOfPlane(b, i), CVPixelBufferGetHeightOfPlane(b, i));
            let mut t: *mut CVMetalTexture = std::ptr::null_mut();
            let r = CVMetalTextureCache::create_texture_from_image(
                None,
                &self.cache,
                b,
                None,
                mf,
                w,
                h,
                i,
                NonNull::from(&mut t),
            );
            let t = CFRetained::from_raw(NonNull::new(t).filter(|_| r == 0)?);
            let raw = CVMetalTextureGetTexture(&t)?;
            // Ekran kartı bitirene kadar kare havuza geri dönmesin.
            let keep = Keep(t, CFRetained::retain(NonNull::from(b)));
            let ht = hal::metal::Device::texture_from_raw(
                raw,
                f,
                MTLTextureType::Type2D,
                1,
                1,
                hal::CopyExtent { width: w as u32, height: h as u32, depth: 1 },
                Some(Box::new(move || drop(keep))),
            );
            Some(d.create_texture_from_hal::<Metal>(
                ht,
                &wgpu::TextureDescriptor {
                    label: Some("cv"),
                    size: wgpu::Extent3d { width: w as u32, height: h as u32, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: f,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                },
                wgpu::wgt::TextureUses::RESOURCE,
            ))
        }
    }
}
