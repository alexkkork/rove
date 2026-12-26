//! The GPU side: pipelines, buffers and the passes of one frame.
//!
//! A frame is (1) the sun's shadow map, (2) the main pass: opaque parts in
//! batches by mesh, the sky where nothing was drawn, transparent parts back
//! to front, the selection box. Depth is reversed (1 near, 0 at infinity) on
//! a 32-bit float buffer. Everything stays inside WebGL2's limits: per-instance
//! vertex attributes, one 400-byte uniform buffer, no storage buffers, no
//! compute, index buffers used only as index buffers.

use crate::meshes::{CpuMesh, MeshKey, Vertex};
use std::collections::HashMap;
use wgpu::util::DeviceExt;

pub const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
pub const SHADOW_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// One part as the GPU reads it (vertex buffer slot 1, one per instance).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Instance {
    pub rotation: [f32; 4],
    pub origin: [f32; 3],
    pub scale: [f32; 3],
    pub offset: [f32; 3],
    /// sRGB colour; alpha = opacity.
    pub color: [u8; 4],
    /// Lighting class, Reflectance * 255, flags, surface pattern.
    pub params: [u8; 4],
}

pub mod flags {
    pub const SELECTED: u8 = 1;
    pub const CAST_SHADOW: u8 = 2;
    pub const CHARACTER: u8 = 4;
    pub const TRUSS: u8 = 8;
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct LineVertex {
    pub position: [f32; 3],
    pub color: [u8; 4],
}

/// The shaders' `Frame` (shaders/common.wgsl): 400 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Uniforms {
    pub view_proj: [[f32; 4]; 4],
    pub inv_view_proj: [[f32; 4]; 4],
    pub light_proj: [[f32; 4]; 4],
    pub camera: [f32; 4],
    pub light_dir: [f32; 4],
    pub light_color: [f32; 4],
    pub ambient: [f32; 4],
    pub outdoor: [f32; 4],
    pub fog_color: [f32; 4],
    pub fog: [f32; 4],
    pub zenith: [f32; 4],
    pub horizon: [f32; 4],
    pub ground: [f32; 4],
    pub sun: [f32; 4],
    pub params: [f32; 4],
    pub highlight: [f32; 4],
}

/// A run of instances drawn with one mesh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Batch {
    pub key: MeshKey,
    pub two_sided: bool,
    pub start: u32,
    pub count: u32,
}

/// Everything one frame draws.
#[derive(Clone, Debug, Default)]
pub struct DrawList {
    pub instances: Vec<Instance>,
    pub opaque: Vec<Batch>,
    pub blended: Vec<Batch>,
    pub lines: Vec<LineVertex>,
    /// An opaque part glows (Neon, cracked lava): the glow passes run on high quality.
    pub glowing: bool,
}

impl DrawList {
    pub fn clear(&mut self) {
        self.instances.clear();
        self.opaque.clear();
        self.blended.clear();
        self.lines.clear();
        self.glowing = false;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrawStats {
    pub draw_calls: u32,
    pub triangles: u64,
    pub instances: u32,
}

struct GpuMesh {
    vertex: wgpu::Buffer,
    index: wgpu::Buffer,
    format: wgpu::IndexFormat,
    count: u32,
    bytes: u64,
}

struct Pipes {
    opaque: wgpu::RenderPipeline,
    opaque_two_sided: wgpu::RenderPipeline,
    blended: wgpu::RenderPipeline,
    blended_two_sided: wgpu::RenderPipeline,
    sky: wgpu::RenderPipeline,
    lines: wgpu::RenderPipeline,
}

struct Targets {
    width: u32,
    height: u32,
    samples: u32,
    depth: wgpu::TextureView,
    color: Option<wgpu::TextureView>,
}

struct GrowBuffer {
    buffer: wgpu::Buffer,
    capacity: u64,
    usage: wgpu::BufferUsages,
    label: &'static str,
}

impl GrowBuffer {
    fn new(device: &wgpu::Device, label: &'static str, usage: wgpu::BufferUsages, capacity: u64) -> Self {
        let buffer = device.create_buffer(&wgpu::BufferDescriptor { label: Some(label), size: capacity, usage: usage | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
        GrowBuffer { buffer, capacity, usage, label }
    }

    fn write(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let needed = (bytes.len() as u64).next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT);
        if needed > self.capacity {
            *self = GrowBuffer::new(device, self.label, self.usage, needed.max(self.capacity * 2));
        }
        if (bytes.len() as u64).is_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT) {
            queue.write_buffer(&self.buffer, 0, bytes);
        } else {
            let mut padded = bytes.to_vec();
            padded.resize(needed as usize, 0);
            queue.write_buffer(&self.buffer, 0, &padded);
        }
    }
}

pub struct Renderer {
    pub format: wgpu::TextureFormat,
    /// The shaders encode sRGB themselves (the target format isn't sRGB).
    pub encode_srgb: bool,
    samples: u32,
    uniform: wgpu::Buffer,
    frame_layout: wgpu::BindGroupLayout,
    main_layout: wgpu::BindGroupLayout,
    frame_group: wgpu::BindGroup,
    main_group: wgpu::BindGroup,
    scene_module: wgpu::ShaderModule,
    sky_module: wgpu::ShaderModule,
    line_module: wgpu::ShaderModule,
    shadow_pipe: wgpu::RenderPipeline,
    pipes: Pipes,
    shadow_size: u32,
    shadow_view: wgpu::TextureView,
    shadow_sampler: wgpu::Sampler,
    targets: Option<Targets>,
    instances: GrowBuffer,
    lines: GrowBuffer,
    meshes: HashMap<MeshKey, GpuMesh>,
    /// GPU bytes held by mesh assets (primitives not counted).
    pub mesh_bytes: u64,
    glow: GlowPipes,
    glow_targets: Option<GlowTargets>,
}

/// The glow image's format (a quarter of the frame's size).
const GLOW_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

struct GlowPipes {
    parts: wgpu::RenderPipeline,
    parts_two_sided: wgpu::RenderPipeline,
    blur_h: wgpu::RenderPipeline,
    blur_v: wgpu::RenderPipeline,
    add: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

struct GlowTargets {
    width: u32,
    height: u32,
    a: wgpu::TextureView,
    b: wgpu::TextureView,
    depth: wgpu::TextureView,
    read_a: wgpu::BindGroup,
    read_b: wgpu::BindGroup,
}

fn glow_pipes(device: &wgpu::Device, main_layout: &wgpu::BindGroupLayout, scene: &wgpu::ShaderModule, format: wgpu::TextureFormat, encode_srgb: bool) -> GlowPipes {
    let post = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("rove glow"), source: wgpu::ShaderSource::Wgsl(include_str!("shaders/post.wgsl").into()) });
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("rove glow"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Float { filterable: true }, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false },
                count: None,
            },
            wgpu::BindGroupLayoutEntry { binding: 1, visibility: wgpu::ShaderStages::FRAGMENT, ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering), count: None },
        ],
    });
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("rove glow"),
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });
    let parts_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some("rove glow parts"), bind_group_layouts: &[Some(main_layout)], immediate_size: 0 });
    let post_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some("rove glow post"), bind_group_layouts: &[Some(&layout)], immediate_size: 0 });
    let buffers = part_buffers();
    let parts = |cull: Option<wgpu::Face>| {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rove glow parts"),
            layout: Some(&parts_layout),
            vertex: wgpu::VertexState { module: scene, entry_point: Some("vs_main"), compilation_options: Default::default(), buffers: &buffers },
            primitive: primitive(wgpu::PrimitiveTopology::TriangleList, cull),
            depth_stencil: depth_state(DEPTH_FORMAT, true, wgpu::CompareFunction::Greater, wgpu::DepthBiasState::default()),
            multisample: multisample(1),
            fragment: Some(wgpu::FragmentState {
                module: scene,
                entry_point: Some("fs_glow"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState { format: GLOW_FORMAT, blend: None, write_mask: wgpu::ColorWrites::ALL })],
            }),
            multiview_mask: None,
            cache: None,
        })
    };
    let post_pipe = |entry: &str, target: wgpu::TextureFormat, blend: Option<wgpu::BlendState>| {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(entry),
            layout: Some(&post_layout),
            vertex: wgpu::VertexState { module: &post, entry_point: Some("vs_post"), compilation_options: Default::default(), buffers: &[] },
            primitive: primitive(wgpu::PrimitiveTopology::TriangleList, None),
            depth_stencil: None,
            multisample: multisample(1),
            fragment: Some(wgpu::FragmentState {
                module: &post,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState { format: target, blend, write_mask: wgpu::ColorWrites::COLOR })],
            }),
            multiview_mask: None,
            cache: None,
        })
    };
    let add_blend = wgpu::BlendState {
        color: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::One, dst_factor: wgpu::BlendFactor::One, operation: wgpu::BlendOperation::Add },
        alpha: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::Zero, dst_factor: wgpu::BlendFactor::One, operation: wgpu::BlendOperation::Add },
    };
    GlowPipes {
        parts: parts(Some(wgpu::Face::Back)),
        parts_two_sided: parts(None),
        blur_h: post_pipe("fs_blur_h", GLOW_FORMAT, None),
        blur_v: post_pipe("fs_blur_v", GLOW_FORMAT, None),
        add: post_pipe(if encode_srgb { "fs_glow_add_srgb" } else { "fs_glow_add_linear" }, format, Some(add_blend)),
        layout,
        sampler,
    }
}

fn shader(device: &wgpu::Device, label: &str, body: &str) -> wgpu::ShaderModule {
    let source = format!("{}\n{}", include_str!("shaders/common.wgsl"), body);
    device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some(label), source: wgpu::ShaderSource::Wgsl(source.into()) })
}

const VERTEX_ATTRIBUTES: [wgpu::VertexAttribute; 2] = wgpu::vertex_attr_array![0 => Float32x3, 1 => Float32x3];
const INSTANCE_ATTRIBUTES: [wgpu::VertexAttribute; 6] =
    wgpu::vertex_attr_array![2 => Float32x4, 3 => Float32x3, 4 => Float32x3, 5 => Float32x3, 6 => Unorm8x4, 7 => Uint8x4];
const LINE_ATTRIBUTES: [wgpu::VertexAttribute; 2] = wgpu::vertex_attr_array![0 => Float32x3, 1 => Unorm8x4];

fn part_buffers() -> [Option<wgpu::VertexBufferLayout<'static>>; 2] {
    [
        Some(wgpu::VertexBufferLayout { array_stride: std::mem::size_of::<Vertex>() as u64, step_mode: wgpu::VertexStepMode::Vertex, attributes: &VERTEX_ATTRIBUTES }),
        Some(wgpu::VertexBufferLayout { array_stride: std::mem::size_of::<Instance>() as u64, step_mode: wgpu::VertexStepMode::Instance, attributes: &INSTANCE_ATTRIBUTES }),
    ]
}

fn depth_state(format: wgpu::TextureFormat, write: bool, compare: wgpu::CompareFunction, bias: wgpu::DepthBiasState) -> Option<wgpu::DepthStencilState> {
    Some(wgpu::DepthStencilState { format, depth_write_enabled: Some(write), depth_compare: Some(compare), stencil: wgpu::StencilState::default(), bias })
}

fn primitive(topology: wgpu::PrimitiveTopology, cull: Option<wgpu::Face>) -> wgpu::PrimitiveState {
    wgpu::PrimitiveState { topology, strip_index_format: None, front_face: wgpu::FrontFace::Ccw, cull_mode: cull, unclipped_depth: false, polygon_mode: wgpu::PolygonMode::Fill, conservative: false }
}

fn multisample(count: u32) -> wgpu::MultisampleState {
    wgpu::MultisampleState { count, mask: !0, alpha_to_coverage_enabled: false }
}

impl Renderer {
    /// `samples`: 1 or 4 (MSAA). `shadow_size`: texels per side, 0 = no shadows.
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat, samples: u32, shadow_size: u32) -> Renderer {
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rove frame uniforms"),
            size: std::mem::size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uniform_entry = wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: wgpu::BufferSize::new(std::mem::size_of::<Uniforms>() as u64) },
            count: None,
        };
        let frame_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: Some("rove frame"), entries: &[uniform_entry] });
        let main_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rove main"),
            entries: &[
                uniform_entry,
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Depth, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry { binding: 2, visibility: wgpu::ShaderStages::FRAGMENT, ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Comparison), count: None },
            ],
        });
        let frame_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("rove frame"),
            layout: &frame_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: uniform.as_entire_binding() }],
        });
        let shadow_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("rove shadow"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            compare: Some(wgpu::CompareFunction::LessEqual),
            ..Default::default()
        });
        let scene_module = shader(device, "rove scene", include_str!("shaders/scene.wgsl"));
        let sky_module = shader(device, "rove sky", include_str!("shaders/sky.wgsl"));
        let line_module = shader(device, "rove lines", include_str!("shaders/lines.wgsl"));

        let shadow_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some("rove shadow"), bind_group_layouts: &[Some(&frame_layout)], immediate_size: 0 });
        let buffers = part_buffers();
        let shadow_pipe = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rove shadow"),
            layout: Some(&shadow_layout),
            vertex: wgpu::VertexState { module: &scene_module, entry_point: Some("vs_shadow"), compilation_options: Default::default(), buffers: &buffers },
            primitive: primitive(wgpu::PrimitiveTopology::TriangleList, None),
            depth_stencil: depth_state(SHADOW_FORMAT, true, wgpu::CompareFunction::LessEqual, wgpu::DepthBiasState { constant: 2, slope_scale: 2.0, clamp: 0.0 }),
            multisample: multisample(1),
            fragment: None,
            multiview_mask: None,
            cache: None,
        });
        let (shadow_view, size) = shadow_texture(device, shadow_size);
        let main_group = main_group(device, &main_layout, &uniform, &shadow_view, &shadow_sampler);
        let pipes = pipes(device, &main_layout, &scene_module, &sky_module, &line_module, format, samples);
        let encode_srgb = format.remove_srgb_suffix() == format;
        let glow = glow_pipes(device, &main_layout, &scene_module, format, encode_srgb);
        Renderer {
            format,
            encode_srgb,
            samples,
            uniform,
            frame_layout,
            main_layout,
            frame_group,
            main_group,
            scene_module,
            sky_module,
            line_module,
            shadow_pipe,
            pipes,
            shadow_size: size,
            shadow_view,
            shadow_sampler,
            targets: None,
            instances: GrowBuffer::new(device, "rove instances", wgpu::BufferUsages::VERTEX, 64 * 1024),
            lines: GrowBuffer::new(device, "rove lines", wgpu::BufferUsages::VERTEX, 4 * 1024),
            meshes: HashMap::new(),
            mesh_bytes: 0,
            glow,
            glow_targets: None,
        }
    }

    pub fn samples(&self) -> u32 {
        self.samples
    }

    pub fn shadow_size(&self) -> u32 {
        self.shadow_size
    }

    /// Change MSAA (1 or 4): new pipelines and targets.
    pub fn set_samples(&mut self, device: &wgpu::Device, samples: u32) {
        if samples == self.samples {
            return;
        }
        self.samples = samples;
        self.pipes = pipes(device, &self.main_layout, &self.scene_module, &self.sky_module, &self.line_module, self.format, samples);
        self.targets = None;
    }

    /// Change the shadow map's size (0 = off).
    pub fn set_shadow_size(&mut self, device: &wgpu::Device, size: u32) {
        let wanted = size.max(1);
        if wanted == self.shadow_size {
            return;
        }
        let (view, size) = shadow_texture(device, size);
        self.shadow_view = view;
        self.shadow_size = size;
        self.main_group = main_group(device, &self.main_layout, &self.uniform, &self.shadow_view, &self.shadow_sampler);
        let _ = &self.frame_layout;
    }

    pub fn has_mesh(&self, key: MeshKey) -> bool {
        self.meshes.contains_key(&key)
    }

    pub fn upload_mesh(&mut self, device: &wgpu::Device, key: MeshKey, mesh: &CpuMesh) {
        if mesh.vertices.is_empty() || mesh.indices.is_empty() {
            return;
        }
        let vertex = device.create_buffer_init(&wgpu::util::BufferInitDescriptor { label: Some("rove mesh vertices"), contents: bytemuck::cast_slice(&mesh.vertices), usage: wgpu::BufferUsages::VERTEX });
        let (index, format, index_bytes) = if mesh.vertices.len() <= u16::MAX as usize + 1 {
            let short: Vec<u16> = mesh.indices.iter().map(|i| *i as u16).collect();
            let buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor { label: Some("rove mesh indices"), contents: bytemuck::cast_slice(&short), usage: wgpu::BufferUsages::INDEX });
            (buf, wgpu::IndexFormat::Uint16, short.len() as u64 * 2)
        } else {
            let buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor { label: Some("rove mesh indices"), contents: bytemuck::cast_slice(&mesh.indices), usage: wgpu::BufferUsages::INDEX });
            (buf, wgpu::IndexFormat::Uint32, mesh.indices.len() as u64 * 4)
        };
        let bytes = (mesh.vertices.len() * std::mem::size_of::<Vertex>()) as u64 + index_bytes;
        if let Some(old) = self.meshes.insert(key, GpuMesh { vertex, index, format, count: mesh.indices.len() as u32, bytes }) {
            if matches!(key, MeshKey::Asset(_)) {
                self.mesh_bytes -= old.bytes;
            }
        }
        if matches!(key, MeshKey::Asset(_)) {
            self.mesh_bytes += bytes;
        }
    }

    pub fn remove_mesh(&mut self, key: MeshKey) {
        if let Some(old) = self.meshes.remove(&key) {
            if matches!(key, MeshKey::Asset(_)) {
                self.mesh_bytes -= old.bytes;
            }
        }
    }

    /// Mesh assets on the GPU.
    pub fn asset_ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self.meshes.keys().filter_map(|k| if let MeshKey::Asset(id) = k { Some(*id) } else { None }).collect();
        ids.sort_unstable();
        ids
    }

    fn ensure_targets(&mut self, device: &wgpu::Device, width: u32, height: u32) {
        if matches!(&self.targets, Some(t) if t.width == width && t.height == height && t.samples == self.samples) {
            return;
        }
        let size = wgpu::Extent3d { width, height, depth_or_array_layers: 1 };
        let depth = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("rove depth"),
            size,
            mip_level_count: 1,
            sample_count: self.samples,
            dimension: wgpu::TextureDimension::D2,
            format: DEPTH_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let color = (self.samples > 1).then(|| {
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some("rove msaa"),
                    size,
                    mip_level_count: 1,
                    sample_count: self.samples,
                    dimension: wgpu::TextureDimension::D2,
                    format: self.format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                })
                .create_view(&wgpu::TextureViewDescriptor::default())
        });
        self.targets = Some(Targets { width, height, samples: self.samples, depth: depth.create_view(&wgpu::TextureViewDescriptor::default()), color });
    }

    fn ensure_glow_targets(&mut self, device: &wgpu::Device, width: u32, height: u32) {
        let (w, h) = ((width / 4).max(1), (height / 4).max(1));
        if matches!(&self.glow_targets, Some(g) if g.width == w && g.height == h) {
            return;
        }
        let texture = |label: &str, format: wgpu::TextureFormat, usage: wgpu::TextureUsages| {
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                })
                .create_view(&wgpu::TextureViewDescriptor::default())
        };
        let both = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
        let a = texture("rove glow a", GLOW_FORMAT, both);
        let b = texture("rove glow b", GLOW_FORMAT, both);
        let depth = texture("rove glow depth", DEPTH_FORMAT, wgpu::TextureUsages::RENDER_ATTACHMENT);
        let read = |view: &wgpu::TextureView| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("rove glow read"),
                layout: &self.glow.layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(view) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.glow.sampler) },
                ],
            })
        };
        let (read_a, read_b) = (read(&a), read(&b));
        self.glow_targets = Some(GlowTargets { width: w, height: h, a, b, depth, read_a, read_b });
    }

    /// Draws one frame into `target` (`width` x `height` pixels, `self.format`).
    /// `glow`: run the Neon glow passes (high quality) when something glows.
    #[allow(clippy::too_many_arguments)]
    pub fn render(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, target: &wgpu::TextureView, width: u32, height: u32, uniforms: &Uniforms, list: &DrawList, shadows: bool, glow: bool) -> DrawStats {
        let (width, height) = (width.max(1), height.max(1));
        self.ensure_targets(device, width, height);
        let glow = glow && list.glowing;
        if glow {
            self.ensure_glow_targets(device, width, height);
        }
        queue.write_buffer(&self.uniform, 0, bytemuck::bytes_of(uniforms));
        self.instances.write(device, queue, bytemuck::cast_slice(&list.instances));
        self.lines.write(device, queue, bytemuck::cast_slice(&list.lines));
        let mut stats = DrawStats::default();
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("rove frame") });

        if shadows && self.shadow_size > 1 {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rove shadow"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.shadow_view,
                    depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(1.0), store: wgpu::StoreOp::Store }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
            pass.set_pipeline(&self.shadow_pipe);
            pass.set_bind_group(0, &self.frame_group, &[]);
            for batch in &list.opaque {
                draw_batch(&mut pass, &self.meshes, &self.instances.buffer, batch, &mut stats);
            }
        }

        {
            let targets = self.targets.as_ref().expect("targets were just made");
            let (view, resolve) = match &targets.color {
                Some(msaa) => (msaa, Some(target)),
                None => (target, None),
            };
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rove main"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: resolve,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: if resolve.is_some() { wgpu::StoreOp::Discard } else { wgpu::StoreOp::Store } },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &targets.depth,
                    depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(0.0), store: wgpu::StoreOp::Discard }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
            pass.set_bind_group(0, &self.main_group, &[]);
            let mut current: Option<bool> = None;
            for batch in &list.opaque {
                if current != Some(batch.two_sided) {
                    pass.set_pipeline(if batch.two_sided { &self.pipes.opaque_two_sided } else { &self.pipes.opaque });
                    current = Some(batch.two_sided);
                }
                draw_batch(&mut pass, &self.meshes, &self.instances.buffer, batch, &mut stats);
            }
            pass.set_pipeline(&self.pipes.sky);
            pass.draw(0..3, 0..1);
            stats.draw_calls += 1;
            let mut current: Option<bool> = None;
            for batch in &list.blended {
                if current != Some(batch.two_sided) {
                    pass.set_pipeline(if batch.two_sided { &self.pipes.blended_two_sided } else { &self.pipes.blended });
                    current = Some(batch.two_sided);
                }
                draw_batch(&mut pass, &self.meshes, &self.instances.buffer, batch, &mut stats);
            }
            if !list.lines.is_empty() {
                pass.set_pipeline(&self.pipes.lines);
                pass.set_vertex_buffer(0, self.lines.buffer.slice(..(list.lines.len() * std::mem::size_of::<LineVertex>()) as u64));
                pass.draw(0..list.lines.len() as u32, 0..1);
                stats.draw_calls += 1;
            }
        }
        if glow {
            let g = self.glow_targets.as_ref().expect("glow targets were just made");
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("rove glow parts"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &g.a,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                    })],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: &g.depth,
                        depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(0.0), store: wgpu::StoreOp::Discard }),
                        stencil_ops: None,
                    }),
                    ..Default::default()
                });
                pass.set_bind_group(0, &self.main_group, &[]);
                let mut current: Option<bool> = None;
                for batch in &list.opaque {
                    if current != Some(batch.two_sided) {
                        pass.set_pipeline(if batch.two_sided { &self.glow.parts_two_sided } else { &self.glow.parts });
                        current = Some(batch.two_sided);
                    }
                    draw_batch(&mut pass, &self.meshes, &self.instances.buffer, batch, &mut stats);
                }
            }
            let steps: [(&wgpu::TextureView, &wgpu::BindGroup, &wgpu::RenderPipeline, wgpu::LoadOp<wgpu::Color>); 3] = [
                (&g.b, &g.read_a, &self.glow.blur_h, wgpu::LoadOp::Clear(wgpu::Color::BLACK)),
                (&g.a, &g.read_b, &self.glow.blur_v, wgpu::LoadOp::Clear(wgpu::Color::BLACK)),
                (target, &g.read_a, &self.glow.add, wgpu::LoadOp::Load),
            ];
            for (view, group, pipe, load) in steps {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("rove glow post"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment { view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load, store: wgpu::StoreOp::Store } })],
                    ..Default::default()
                });
                pass.set_pipeline(pipe);
                pass.set_bind_group(0, group, &[]);
                pass.draw(0..3, 0..1);
                stats.draw_calls += 1;
            }
        }
        queue.submit([encoder.finish()]);
        stats.instances = list.instances.len() as u32;
        stats
    }
}

fn draw_batch(pass: &mut wgpu::RenderPass<'_>, meshes: &HashMap<MeshKey, GpuMesh>, instances: &wgpu::Buffer, batch: &Batch, stats: &mut DrawStats) {
    if batch.count == 0 {
        return;
    }
    let Some(mesh) = meshes.get(&batch.key) else { return };
    let stride = std::mem::size_of::<Instance>() as u64;
    pass.set_vertex_buffer(0, mesh.vertex.slice(..));
    pass.set_vertex_buffer(1, instances.slice(batch.start as u64 * stride..(batch.start + batch.count) as u64 * stride));
    pass.set_index_buffer(mesh.index.slice(..), mesh.format);
    pass.draw_indexed(0..mesh.count, 0, 0..batch.count);
    stats.draw_calls += 1;
    stats.triangles += (mesh.count / 3) as u64 * batch.count as u64;
}

fn shadow_texture(device: &wgpu::Device, size: u32) -> (wgpu::TextureView, u32) {
    let size = size.max(1);
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rove shadow map"),
        size: wgpu::Extent3d { width: size, height: size, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: SHADOW_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    (texture.create_view(&wgpu::TextureViewDescriptor::default()), size)
}

fn main_group(device: &wgpu::Device, layout: &wgpu::BindGroupLayout, uniform: &wgpu::Buffer, shadow: &wgpu::TextureView, sampler: &wgpu::Sampler) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("rove main"),
        layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: uniform.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(shadow) },
            wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(sampler) },
        ],
    })
}

fn pipes(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    scene: &wgpu::ShaderModule,
    sky: &wgpu::ShaderModule,
    lines: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    samples: u32,
) -> Pipes {
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some("rove main"), bind_group_layouts: &[Some(layout)], immediate_size: 0 });
    let buffers = part_buffers();
    let part = |label: &str, cull: Option<wgpu::Face>, blend: Option<wgpu::BlendState>, write: bool| {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState { module: scene, entry_point: Some("vs_main"), compilation_options: Default::default(), buffers: &buffers },
            primitive: primitive(wgpu::PrimitiveTopology::TriangleList, cull),
            depth_stencil: depth_state(DEPTH_FORMAT, write, wgpu::CompareFunction::Greater, wgpu::DepthBiasState::default()),
            multisample: multisample(samples),
            fragment: Some(wgpu::FragmentState {
                module: scene,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState { format, blend, write_mask: wgpu::ColorWrites::ALL })],
            }),
            multiview_mask: None,
            cache: None,
        })
    };
    let alpha = Some(wgpu::BlendState::ALPHA_BLENDING);
    let opaque = part("rove opaque", Some(wgpu::Face::Back), None, true);
    let opaque_two_sided = part("rove opaque (two-sided)", None, None, true);
    let blended = part("rove transparent", Some(wgpu::Face::Back), alpha, false);
    let blended_two_sided = part("rove transparent (two-sided)", None, alpha, false);
    let sky = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("rove sky"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState { module: sky, entry_point: Some("vs_sky"), compilation_options: Default::default(), buffers: &[] },
        primitive: primitive(wgpu::PrimitiveTopology::TriangleList, None),
        depth_stencil: depth_state(DEPTH_FORMAT, false, wgpu::CompareFunction::GreaterEqual, wgpu::DepthBiasState::default()),
        multisample: multisample(samples),
        fragment: Some(wgpu::FragmentState {
            module: sky,
            entry_point: Some("fs_sky"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState { format, blend: None, write_mask: wgpu::ColorWrites::ALL })],
        }),
        multiview_mask: None,
        cache: None,
    });
    let line_buffers = [Some(wgpu::VertexBufferLayout { array_stride: std::mem::size_of::<LineVertex>() as u64, step_mode: wgpu::VertexStepMode::Vertex, attributes: &LINE_ATTRIBUTES })];
    let lines = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("rove lines"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState { module: lines, entry_point: Some("vs_line"), compilation_options: Default::default(), buffers: &line_buffers },
        primitive: primitive(wgpu::PrimitiveTopology::LineList, None),
        depth_stencil: depth_state(DEPTH_FORMAT, false, wgpu::CompareFunction::Always, wgpu::DepthBiasState::default()),
        multisample: multisample(samples),
        fragment: Some(wgpu::FragmentState {
            module: lines,
            entry_point: Some("fs_line"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState { format, blend: alpha, write_mask: wgpu::ColorWrites::ALL })],
        }),
        multiview_mask: None,
        cache: None,
    });
    Pipes { opaque, opaque_two_sided, blended, blended_two_sided, sky, lines }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_structs_have_the_layouts_the_shaders_read() {
        assert_eq!(std::mem::size_of::<Instance>(), 60);
        assert_eq!(std::mem::size_of::<LineVertex>(), 16);
        assert_eq!(std::mem::size_of::<Vertex>(), 24);
        assert_eq!(std::mem::size_of::<Uniforms>(), 400);
        // Attribute offsets follow the struct's fields.
        assert_eq!(INSTANCE_ATTRIBUTES[1].offset, 16);
        assert_eq!(INSTANCE_ATTRIBUTES[4].offset, 52);
        assert_eq!(INSTANCE_ATTRIBUTES[5].offset, 56);
    }

    #[test]
    fn the_shaders_validate_and_translate_to_webgl2() {
        use naga::back::glsl;
        use naga::ShaderStage::{Fragment, Vertex};
        // naga (wgpu's shader compiler) checks them the way every backend will, and
        // writes the GLSL ES 3.00 that WebGL2 runs.
        type Shader<'a> = (&'a str, &'a str, &'a [(naga::ShaderStage, &'a str)]);
        let shaders: [Shader; 3] = [
            ("scene", include_str!("shaders/scene.wgsl"), &[(Vertex, "vs_main"), (Vertex, "vs_shadow"), (Fragment, "fs_main"), (Fragment, "fs_glow")]),
            ("sky", include_str!("shaders/sky.wgsl"), &[(Vertex, "vs_sky"), (Fragment, "fs_sky")]),
            ("lines", include_str!("shaders/lines.wgsl"), &[(Vertex, "vs_line"), (Fragment, "fs_line")]),
        ];
        let post: Shader =
            ("post", include_str!("shaders/post.wgsl"), &[(Vertex, "vs_post"), (Fragment, "fs_blur_h"), (Fragment, "fs_blur_v"), (Fragment, "fs_glow_add_srgb"), (Fragment, "fs_glow_add_linear")]);
        for (name, body, entries) in shaders.into_iter().chain([post]) {
            let source = if name == "post" { body.to_string() } else { format!("{}\n{}", include_str!("shaders/common.wgsl"), body) };
            let module = naga::front::wgsl::parse_str(&source).unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(&source)));
            let info = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::empty())
                .validate(&module)
                .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            for (stage, entry) in entries {
                let options = glsl::Options { version: glsl::Version::Embedded { version: 300, is_webgl: true }, ..Default::default() };
                let pipeline = glsl::PipelineOptions { shader_stage: *stage, entry_point: entry.to_string(), multiview: None };
                let mut out = String::new();
                glsl::Writer::new(&mut out, &module, &info, &options, &pipeline, naga::proc::BoundsCheckPolicies::default())
                    .and_then(|mut w| w.write())
                    .unwrap_or_else(|e| panic!("{name}/{entry} for WebGL2: {e:?}"));
                assert!(out.starts_with("#version 300 es"), "{name}/{entry}");
            }
        }
    }
}
