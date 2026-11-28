//! The peer's shared screen as an egui texture.
//!
//! Decoded frames are NV12 (limited-range BT.601). With the wgpu renderer the two
//! planes are uploaded as they are (1.5 bytes per pixel, versus 4 for RGBA) and a
//! render pass converts them to RGB on the GPU, into a texture egui draws directly:
//! at 1440p and 120 fps a CPU conversion alone would take a core. Without wgpu
//! (e.g. a glow fallback) frames are converted on the CPU.

use eframe::egui::{self, ColorImage, TextureHandle, TextureId, Vec2};
use eframe::egui_wgpu::{RenderState, wgpu};

use call_video::DecodedFrame;

/// The remote video texture, updated with each decoded frame.
pub struct RemoteVideo {
    gpu: Option<Nv12Renderer>,
    cpu: Option<TextureHandle>,
}

impl RemoteVideo {
    pub fn new(render_state: Option<RenderState>) -> Self {
        Self { gpu: render_state.map(Nv12Renderer::new), cpu: None }
    }

    /// Show `frame` from now on.
    pub fn update(&mut self, ctx: &egui::Context, frame: &DecodedFrame) {
        let (w, h) = (frame.width as usize, frame.height as usize);
        let max_side = ctx.input(|i| i.max_texture_side);
        let (cw, ch) = (frame.chroma_width() as usize, frame.chroma_height() as usize);
        if w == 0 || h == 0 || w > max_side || h > max_side || frame.y.len() != w * h || frame.uv.len() != cw * ch * 2 {
            tracing::warn!("dropping malformed frame {w}x{h} ({} + {} bytes)", frame.y.len(), frame.uv.len());
            return;
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.upload(frame);
            return;
        }
        let img = ColorImage::from_rgba_unmultiplied([w, h], &frame.to_rgba());
        match &mut self.cpu {
            Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
            None => self.cpu = Some(ctx.load_texture("remote-screen", img, egui::TextureOptions::LINEAR)),
        }
    }

    /// The texture to draw and its size in pixels, once a frame has arrived.
    pub fn texture(&self) -> Option<(TextureId, Vec2)> {
        if let Some(gpu) = &self.gpu {
            return gpu.texture();
        }
        self.cpu.as_ref().map(|t| (t.id(), t.size_vec2()))
    }

    /// Forget the current picture (the share ended).
    pub fn clear(&mut self) {
        self.cpu = None;
        if let Some(gpu) = &mut self.gpu {
            gpu.clear();
        }
    }
}

const SHADER: &str = r"
@group(0) @binding(0) var y_plane: texture_2d<f32>;
@group(0) @binding(1) var uv_plane: texture_2d<f32>;
@group(0) @binding(2) var bilinear: sampler;

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

// One triangle covering the target.
@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> VertexOut {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var out: VertexOut;
    out.position = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    out.uv = uv;
    return out;
}

// Limited-range BT.601 to gamma-encoded RGB (egui textures are gamma space).
@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let y = (textureSample(y_plane, bilinear, in.uv).r - 16.0 / 255.0) * (255.0 / 219.0);
    let c = (textureSample(uv_plane, bilinear, in.uv).rg - vec2<f32>(128.0 / 255.0)) * (255.0 / 224.0);
    let rgb = vec3<f32>(
        y + 1.402 * c.y,
        y - 0.344136 * c.x - 0.714136 * c.y,
        y + 1.772 * c.x,
    );
    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
";

/// Converts NV12 frames to an RGBA texture registered with egui.
struct Nv12Renderer {
    rs: RenderState,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    target: Option<Target>,
    /// Kept across size changes, so egui keeps drawing the same id.
    id: Option<TextureId>,
}

/// Textures for one frame size.
struct Target {
    width: u32,
    height: u32,
    y: wgpu::Texture,
    uv: wgpu::Texture,
    out_view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
    /// Whether `out` holds a converted frame.
    filled: bool,
}

impl Nv12Renderer {
    fn new(rs: RenderState) -> Self {
        let device = &rs.device;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nv12 to rgb"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let plane = |binding| wgpu::BindGroupLayoutEntry {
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
            label: Some("nv12 planes"),
            entries: &[
                plane(0),
                plane(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nv12 to rgb"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nv12 to rgb"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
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
            label: Some("nv12 planes"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self { rs, pipeline, layout, sampler, target: None, id: None }
    }

    fn texture(&self) -> Option<(TextureId, Vec2)> {
        let t = self.target.as_ref().filter(|t| t.filled)?;
        Some((self.id?, Vec2::new(t.width as f32, t.height as f32)))
    }

    fn clear(&mut self) {
        self.target = None;
        if let Some(id) = self.id.take() {
            self.rs.renderer.write().free_texture(&id);
        }
    }

    fn make_target(&mut self, width: u32, height: u32) {
        let device = &self.rs.device;
        let texture = |label, w, h, format, usage| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
        };
        let upload = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
        let y = texture("remote luma", width, height, wgpu::TextureFormat::R8Unorm, upload);
        let uv = texture(
            "remote chroma",
            width.div_ceil(2),
            height.div_ceil(2),
            wgpu::TextureFormat::Rg8Unorm,
            upload,
        );
        let out = texture(
            "remote screen",
            width,
            height,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
        );
        let out_view = out.create_view(&Default::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nv12 planes"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&y.create_view(&Default::default())),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&uv.create_view(&Default::default())),
                },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.sampler) },
            ],
        });
        let mut renderer = self.rs.renderer.write();
        match self.id {
            Some(id) => renderer.update_egui_texture_from_wgpu_texture(device, &out_view, wgpu::FilterMode::Linear, id),
            None => self.id = Some(renderer.register_native_texture(device, &out_view, wgpu::FilterMode::Linear)),
        }
        self.target = Some(Target { width, height, y, uv, out_view, bind_group, filled: false });
    }

    fn upload(&mut self, frame: &DecodedFrame) {
        let (w, h) = (frame.width, frame.height);
        if self.target.as_ref().is_none_or(|t| (t.width, t.height) != (w, h)) {
            self.make_target(w, h);
        }
        let Some(t) = &mut self.target else { return };
        let queue = &self.rs.queue;
        let write = |texture: &wgpu::Texture, data: &[u8], bytes_per_row, width, height| {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                data,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(bytes_per_row), rows_per_image: None },
                wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            );
        };
        let (cw, ch) = (frame.chroma_width(), frame.chroma_height());
        write(&t.y, &frame.y, w, w, h);
        write(&t.uv, &frame.uv, cw * 2, cw, ch);

        let mut encoder =
            self.rs.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("nv12 to rgb") });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("nv12 to rgb"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &t.out_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &t.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        queue.submit([encoder.finish()]);
        t.filled = true;
    }
}

impl Drop for Nv12Renderer {
    fn drop(&mut self) {
        self.clear();
    }
}
