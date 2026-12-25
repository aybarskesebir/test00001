//! NV12 kareleri ekran kartında renge çevirip çizer.

use std::collections::HashMap;

use eframe::{
    egui::{self, Rect},
    egui_wgpu::{self, CallbackResources, CallbackTrait, ScreenDescriptor},
};
use wgpu::util::DeviceExt;

use crate::video::VideoFrame;

const SHADER: &str = r#"
struct U { size: vec2<f32>, out: vec2<f32>, mirror: f32, radius: f32, crop: vec2<f32> };
@group(0) @binding(0) var ty: texture_2d<f32>;
@group(0) @binding(1) var tc: texture_2d<f32>;
@group(0) @binding(2) var sm: sampler;
@group(0) @binding(3) var<uniform> u: U;
struct V { @builtin(position) p: vec4<f32>, @location(0) uv: vec2<f32> };
@vertex fn vs(@builtin(vertex_index) i: u32) -> V {
    let c = vec2<f32>(f32(i & 1u), f32(i >> 1u));
    var o: V;
    o.p = vec4<f32>(c.x * 2.0 - 1.0, 1.0 - c.y * 2.0, 0.0, 1.0);
    o.uv = c;
    return o;
}
@fragment fn fs(i: V) -> @location(0) vec4<f32> {
    // crop < 1: kutuyu doldurmak için kenarlardan kırp
    var uv = (i.uv - vec2(0.5)) * u.crop + vec2(0.5);
    if (u.mirror > 0.5) { uv.x = 1.0 - uv.x; }
    // 4K kareyi küçük pencerede gösterirken ince yazılar kırılmasın:
    // bir ekran pikselinin kapladığı alandan 4 örnek al.
    let d = 0.25 / u.out * u.crop;
    let k = u.size * u.crop / u.out;
    var y: f32;
    if (max(k.x, k.y) > 1.2) {
        y = (textureSample(ty, sm, uv + vec2(-d.x, -d.y)).r + textureSample(ty, sm, uv + vec2(d.x, -d.y)).r
           + textureSample(ty, sm, uv + vec2(-d.x, d.y)).r + textureSample(ty, sm, uv + vec2(d.x, d.y)).r) * 0.25;
    } else {
        y = textureSample(ty, sm, uv).r;
    }
    let c = textureSample(tc, sm, uv).rg - vec2(128.0 / 255.0);
    let l = (y - 16.0 / 255.0) * (255.0 / 219.0);
    let k2 = 255.0 / 224.0;
    let rgb = clamp(vec3(l + 1.5748 * c.y * k2, l - (0.1873 * c.x + 0.4681 * c.y) * k2, l + 1.8556 * c.x * k2), vec3(0.0), vec3(1.0));
    // Yuvarlatılmış köşe
    let p = i.uv * u.out;
    let q = abs(p - u.out * 0.5) - (u.out * 0.5 - vec2(u.radius));
    let dist = length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - u.radius;
    let a = clamp(0.5 - dist, 0.0, 1.0);
    return vec4(rgb * a, a);
}
"#;

struct Tex {
    id: u64,
    size: (u32, u32),
    y: Option<wgpu::Texture>,
    c: Option<wgpu::Texture>,
    bind: wgpu::BindGroup,
    uni: wgpu::Buffer,
    seen: u64,
}

pub struct Renderer {
    pipe: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    smp: wgpu::Sampler,
    tex: HashMap<u64, Tex>,
    tick: u64,
    #[cfg(target_os = "macos")]
    metal: Option<crate::video::metal::Importer>,
}

pub fn install(rs: &egui_wgpu::RenderState) {
    let d = &rs.device;
    let sh = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nv12"),
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    let tx = |b: u32| wgpu::BindGroupLayoutEntry {
        binding: b,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("nv12"),
        entries: &[
            tx(0),
            tx(1),
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 3,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ],
    });
    let pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("nv12"),
        bind_group_layouts: &[Some(&layout)],
        ..Default::default()
    });
    let pipe = d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("nv12"),
        layout: Some(&pl),
        vertex: wgpu::VertexState { module: &sh, entry_point: Some("vs"), buffers: &[], compilation_options: Default::default() },
        fragment: Some(wgpu::FragmentState {
            module: &sh,
            entry_point: Some("fs"),
            targets: &[Some(wgpu::ColorTargetState {
                format: rs.target_format,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    });
    let smp = d.create_sampler(&wgpu::SamplerDescriptor {
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });
    rs.renderer.write().callback_resources.insert(Renderer {
        pipe,
        layout,
        smp,
        tex: HashMap::new(),
        tick: 0,
        #[cfg(target_os = "macos")]
        metal: crate::video::metal::Importer::new(d),
    });
}

struct Cb {
    key: u64,
    id: u64,
    frame: VideoFrame,
    out: [f32; 2],
    mirror: bool,
    radius: f32,
    crop: [f32; 2],
}

/// `cover`: görüntü kutuyu doldurur, taşan kenar kırpılır.
#[allow(clippy::too_many_arguments)]
pub fn paint(ui: &egui::Ui, rect: Rect, key: u64, id: u64, frame: VideoFrame, mirror: bool, radius: f32, cover: bool) {
    let k = ui.ctx().pixels_per_point();
    let r = (rect.width() / rect.height().max(1.0)) / (frame.w as f32 / frame.h.max(1) as f32);
    let crop = match cover {
        true if r > 1.0 => [1.0, 1.0 / r],
        true => [r, 1.0],
        false => [1.0, 1.0],
    };
    let cb = Cb { key, id, frame, out: [rect.width() * k, rect.height() * k], mirror, radius: radius * k, crop };
    ui.painter().add(egui_wgpu::Callback::new_paint_callback(rect, cb));
}

/// Görüntüyü oranını bozmadan kutuya oturt.
pub fn contain(b: Rect, w: u32, h: u32) -> Rect {
    let k = (b.width() / w as f32).min(b.height() / h as f32);
    Rect::from_center_size(b.center(), egui::vec2(w as f32 * k, h as f32 * k))
}

fn plane(d: &wgpu::Device, w: u32, h: u32, f: wgpu::TextureFormat) -> wgpu::Texture {
    d.create_texture(&wgpu::TextureDescriptor {
        label: Some("nv12"),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: f,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn upload(q: &wgpu::Queue, t: &wgpu::Texture, b: &[u8], stride: usize, w: u32, h: u32) {
    // Son satır, satır adımı kadar uzun olmayabilir.
    if stride * (h as usize - 1) + w as usize > b.len() {
        return;
    }
    q.write_texture(
        t.as_image_copy(),
        b,
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride as u32), rows_per_image: None },
        t.size(),
    );
}

impl Renderer {
    fn bind(&self, d: &wgpu::Device, y: &wgpu::Texture, c: &wgpu::Texture, uni: &wgpu::Buffer) -> wgpu::BindGroup {
        let (vy, vc) = (y.create_view(&Default::default()), c.create_view(&Default::default()));
        d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nv12"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&vy) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&vc) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.smp) },
                wgpu::BindGroupEntry { binding: 3, resource: uni.as_entire_binding() },
            ],
        })
    }
}

impl CallbackTrait for Cb {
    fn prepare(
        &self,
        d: &wgpu::Device,
        q: &wgpu::Queue,
        _s: &ScreenDescriptor,
        _e: &mut wgpu::CommandEncoder,
        res: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(r) = res.get_mut::<Renderer>() else { return vec![] };
        r.tick += 1;
        let tick = r.tick;
        // Kapanan yayının 12 MB'lık dokusu ortalıkta kalmasın.
        r.tex.retain(|_, t| tick - t.seen < 240);
        let (w, h) = (self.frame.w, self.frame.h);
        let mut u = [0u8; 32];
        for (i, v) in [w as f32, h as f32, self.out[0], self.out[1], self.mirror as u8 as f32, self.radius, self.crop[0], self.crop[1]].iter().enumerate() {
            u[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let fresh = r.tex.get(&self.key).is_none_or(|t| t.id != self.id);
        #[cfg(target_os = "macos")]
        if fresh
            && let Some(m) = &r.metal
            && let Some(pb) = self.frame.planes.pixel_buffer()
            && let Some((ty, tc)) = m.import(d, pb)
        {
            let uni = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: None,
                contents: &u,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
            let bind = r.bind(d, &ty, &tc, &uni);
            let t = Tex { id: self.id, size: (w, h), y: None, c: None, bind, uni, seen: tick };
            r.tex.insert(self.key, t);
            return vec![];
        }
        if r.tex.get(&self.key).is_none_or(|t| t.size != (w, h) || t.y.is_none()) && fresh {
            let ty = plane(d, w, h, wgpu::TextureFormat::R8Unorm);
            let tc = plane(d, w.div_ceil(2), h.div_ceil(2), wgpu::TextureFormat::Rg8Unorm);
            let uni = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: None,
                contents: &u,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
            let bind = r.bind(d, &ty, &tc, &uni);
            r.tex.insert(self.key, Tex { id: 0, size: (w, h), y: Some(ty), c: Some(tc), bind, uni, seen: tick });
        }
        let Some(t) = r.tex.get_mut(&self.key) else { return vec![] };
        t.seen = tick;
        q.write_buffer(&t.uni, 0, &u);
        if fresh && let (Some(ty), Some(tc)) = (&t.y, &t.c) {
            t.id = self.id;
            self.frame.planes.with(&mut |y, ys, c, cs| {
                upload(q, ty, y, ys, w, h);
                upload(q, tc, c, cs, w.div_ceil(2), h.div_ceil(2));
            });
        }
        vec![]
    }

    fn paint(&self, _i: egui::PaintCallbackInfo, p: &mut wgpu::RenderPass<'static>, res: &CallbackResources) {
        let Some(r) = res.get::<Renderer>() else { return };
        let Some(t) = r.tex.get(&self.key) else { return };
        p.set_pipeline(&r.pipe);
        p.set_bind_group(0, &t.bind, &[]);
        p.draw(0..4, 0..1);
    }
}
