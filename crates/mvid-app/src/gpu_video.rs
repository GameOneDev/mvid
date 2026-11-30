//! YUV -> RGB conversion of video tiles on the GPU.
//!
//! Decoded video arrives as I420. Converting it to RGBA on the CPU (libyuv)
//! and uploading 4 bytes per pixel was most of the app's own work while
//! watching. Instead the three planes are uploaded as they are (1.5 bytes per
//! pixel) and a tiny render pass converts them into an RGBA texture that egui
//! draws like any other image. Same BT.601 limited-range maths as libyuv's
//! `I420ToABGR`, written as gamma-space `Rgba8Unorm` like egui's own textures.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui;
use eframe::egui_wgpu::{self, RenderState, wgpu};

use crate::media::YuvImage;

const SHADER: &str = r#"
@group(0) @binding(0) var t_y: texture_2d<f32>;
@group(0) @binding(1) var t_u: texture_2d<f32>;
@group(0) @binding(2) var t_v: texture_2d<f32>;
@group(0) @binding(3) var s: sampler;

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

// One triangle covering the whole target.
@vertex
fn vs(@builtin(vertex_index) i: u32) -> VOut {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    var o: VOut;
    o.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    o.uv = vec2<f32>(x, y);
    return o;
}

// BT.601 limited range, as libyuv I420ToARGB.
@fragment
fn fs(in: VOut) -> @location(0) vec4<f32> {
    let y = textureSample(t_y, s, in.uv).r;
    let u = textureSample(t_u, s, in.uv).r - 0.5019608;
    let v = textureSample(t_v, s, in.uv).r - 0.5019608;
    let c = 1.1643836 * (y - 0.0627451);
    let rgb = vec3<f32>(
        c + 1.5960268 * v,
        c - 0.3917623 * u - 0.8129676 * v,
        c + 2.0172321 * u,
    );
    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
"#;

/// Shared pipeline state, created once per window.
pub struct YuvRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: Arc<egui::mutex::RwLock<egui_wgpu::Renderer>>,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

/// GPU resources of one video tile: the three planes, the RGBA result and
/// its egui texture id.
pub struct GpuTile {
    id: egui::TextureId,
    size: [u32; 2],
    planes: [wgpu::Texture; 3],
    out: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
    /// Persistently allocated upload buffers, reused round robin.
    staging: Vec<Staging>,
}

/// An upload buffer and whether it is mapped for writing again (the GPU
/// finished copying out of it). `Queue::write_texture` would allocate (and
/// fault in) a fresh staging buffer for every plane of every frame, which
/// costs more CPU time than the copy itself.
struct Staging {
    buf: wgpu::Buffer,
    ready: Arc<AtomicBool>,
}

/// Most upload buffers per tile: one being written, up to two in flight.
const MAX_STAGING: usize = 3;

/// Where each plane goes in an upload buffer: rows padded to
/// [`wgpu::COPY_BYTES_PER_ROW_ALIGNMENT`] as buffer-to-texture copies need.
/// Returns `(offset, row stride, width, height)` per plane and the total size.
pub fn staging_layout(w: u32, h: u32) -> ([(u64, u32, u32, u32); 3], u64) {
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let mut off = 0u64;
    let mut planes = [(0, 0, 0, 0); 3];
    for (i, (pw, ph)) in [(w, h), (cw, ch), (cw, ch)].into_iter().enumerate() {
        let stride = pw.div_ceil(align) * align;
        planes[i] = (off, stride, pw, ph);
        off += u64::from(stride) * u64::from(ph);
    }
    (planes, off)
}

impl GpuTile {
    /// The egui texture showing the converted frame.
    pub fn id(&self) -> egui::TextureId {
        self.id
    }

    /// Size in pixels.
    pub fn size(&self) -> [usize; 2] {
        [self.size[0] as usize, self.size[1] as usize]
    }
}

impl YuvRenderer {
    pub fn new(rs: &RenderState) -> Self {
        let device = rs.device.clone();
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("mvid-yuv"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mvid-yuv"),
            entries: &[
                tex_entry(0),
                tex_entry(1),
                tex_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("mvid-yuv"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("mvid-yuv"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("mvid-yuv"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            device,
            queue: rs.queue.clone(),
            renderer: rs.renderer.clone(),
            pipeline,
            layout,
            sampler,
        }
    }

    fn create_tile(&self, w: u32, h: u32) -> GpuTile {
        let plane = |label, w, h, format, usage| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
        };
        let up = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let r8 = wgpu::TextureFormat::R8Unorm;
        let planes = [
            plane("mvid-y", w, h, r8, up),
            plane("mvid-u", cw, ch, r8, up),
            plane("mvid-v", cw, ch, r8, up),
        ];
        let out_tex = plane(
            "mvid-rgba",
            w,
            h,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
        );
        let out = out_tex.create_view(&Default::default());
        let views: Vec<wgpu::TextureView> = planes
            .iter()
            .map(|t| t.create_view(&Default::default()))
            .collect();
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("mvid-yuv"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&views[0]),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&views[1]),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&views[2]),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });
        let id = self.renderer.write().register_native_texture(
            &self.device,
            &out,
            wgpu::FilterMode::Linear,
        );
        GpuTile {
            id,
            size: [w, h],
            planes,
            out,
            bind_group,
            staging: Vec::new(),
        }
    }

    /// An upload buffer of `tile` that is mapped and free, if any.
    fn free_staging(&self, tile: &mut GpuTile) -> Option<usize> {
        // Deliver finished map requests (normally already done by the last
        // submit); never blocks.
        let _ = self.device.poll(wgpu::PollType::Poll);
        if let Some(i) = tile
            .staging
            .iter()
            .position(|s| s.ready.load(Ordering::Acquire))
        {
            return Some(i);
        }
        if tile.staging.len() >= MAX_STAGING {
            return None;
        }
        let (_, size) = staging_layout(tile.size[0], tile.size[1]);
        tile.staging.push(Staging {
            buf: self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("mvid-yuv-staging"),
                size,
                usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            }),
            ready: Arc::new(AtomicBool::new(true)),
        });
        Some(tile.staging.len() - 1)
    }

    /// Upload `img` and convert it, into `tile` when its size still fits
    /// (otherwise its resources are replaced).
    pub fn upload(&self, tile: Option<GpuTile>, img: &YuvImage) -> GpuTile {
        let (w, h) = (img.width.max(1), img.height.max(1));
        let mut tile = match tile {
            Some(t) if t.size == [w, h] => t,
            other => {
                if let Some(t) = other {
                    self.free(t);
                }
                self.create_tile(w, h)
            }
        };
        let staged = self.free_staging(&mut tile);
        let (cw, ch) = img.chroma_size();
        let planes = [
            (&tile.planes[0], &img.y, w, h),
            (&tile.planes[1], &img.u, cw.max(1), ch.max(1)),
            (&tile.planes[2], &img.v, cw.max(1), ch.max(1)),
        ];
        if planes
            .iter()
            .any(|(_, data, pw, ph)| data.len() < (pw * ph) as usize)
        {
            return tile; // malformed (never produced by the store)
        }
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("mvid-yuv"),
            });
        let texture = |tex| wgpu::TexelCopyTextureInfo {
            texture: tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        };
        let extent = |pw, ph| wgpu::Extent3d {
            width: pw,
            height: ph,
            depth_or_array_layers: 1,
        };
        if let Some(i) = staged {
            let st = &tile.staging[i];
            let (layout, _) = staging_layout(w, h);
            {
                let mut view = st.buf.get_mapped_range_mut(..);
                for ((_, data, pw, ph), (off, stride, _, _)) in planes.iter().zip(layout) {
                    let (pw, ph, off, stride) =
                        (*pw as usize, *ph as usize, off as usize, stride as usize);
                    if stride == pw {
                        view.slice(off..off + pw * ph)
                            .copy_from_slice(&data[..pw * ph]);
                    } else {
                        for (r, row) in data.chunks_exact(pw).take(ph).enumerate() {
                            let o = off + r * stride;
                            view.slice(o..o + pw).copy_from_slice(row);
                        }
                    }
                }
            }
            st.buf.unmap();
            st.ready.store(false, Ordering::Release);
            for ((tex, _, pw, ph), (off, stride, _, _)) in planes.iter().zip(layout) {
                enc.copy_buffer_to_texture(
                    wgpu::TexelCopyBufferInfo {
                        buffer: &st.buf,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: off,
                            bytes_per_row: Some(stride),
                            rows_per_image: Some(*ph),
                        },
                    },
                    texture(tex),
                    extent(*pw, *ph),
                );
            }
        } else {
            // All upload buffers still in flight (GPU behind): let wgpu stage.
            for (tex, data, pw, ph) in planes {
                self.queue.write_texture(
                    texture(tex),
                    &data[..(pw * ph) as usize],
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(pw),
                        rows_per_image: Some(ph),
                    },
                    extent(pw, ph),
                );
            }
        }
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("mvid-yuv"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &tile.out,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &tile.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit([enc.finish()]);
        if let Some(i) = staged {
            // Writable again once the GPU has copied out of it.
            let ready = tile.staging[i].ready.clone();
            tile.staging[i]
                .buf
                .map_async(wgpu::MapMode::Write, .., move |r| {
                    ready.store(r.is_ok(), Ordering::Release);
                });
        }
        tile
    }

    /// Release a tile's egui texture (its GPU resources go with it).
    pub fn free(&self, tile: GpuTile) {
        self.renderer.write().free_texture(&tile.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Planes follow each other with rows padded to the copy alignment.
    #[test]
    fn staging_rows_are_aligned() {
        let (p, total) = staging_layout(1280, 720);
        assert_eq!(p[0], (0, 1280, 1280, 720));
        assert_eq!(p[1], (1280 * 720, 768, 640, 360));
        assert_eq!(p[2], (1280 * 720 + 768 * 360, 768, 640, 360));
        assert_eq!(total, 1280 * 720 + 2 * 768 * 360);
        // Odd sizes: chroma rounds up.
        let (p, _) = staging_layout(33, 17);
        assert_eq!(p[0], (0, 256, 33, 17));
        assert_eq!((p[1].2, p[1].3), (17, 9));
        for (off, stride, _, _) in p {
            assert_eq!(off % 256, 0);
            assert_eq!(stride % wgpu::COPY_BYTES_PER_ROW_ALIGNMENT, 0);
        }
    }
}
