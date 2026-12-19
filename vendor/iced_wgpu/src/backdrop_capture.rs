//! GPU offscreen backdrop capture and runtime adapter telemetry for TerraLink.
//!
//! Renders frames containing custom glass primitives into a persistent offscreen texture
//! so primitives can sample the live rendered UI underneath via GPU-only copies (zero CPU
//! readback, zero per-frame texture allocation), then blits the result to the swapchain.

use crate::primitive;
use std::sync::{Arc, OnceLock};

/// Real runtime graphics adapter metadata captured when WGPU initializes.
#[derive(Clone, Debug)]
pub struct GpuRuntimeInfo {
    pub adapter_name: String,
    pub backend: String,
    pub device_type: String,
    pub driver: String,
    pub driver_info: String,
    pub is_software_adapter: bool,
}

static GPU_INFO: OnceLock<GpuRuntimeInfo> = OnceLock::new();
static GPU_INIT_ERROR: OnceLock<String> = OnceLock::new();

pub fn record_gpu_info(info: &wgpu::AdapterInfo) {
    let name_lower = info.name.to_ascii_lowercase();
    let is_software = matches!(info.device_type, wgpu::DeviceType::Cpu)
        || name_lower.contains("microsoft basic render")
        || name_lower.contains("llvmpipe")
        || name_lower.contains("swiftshader")
        || name_lower.contains("software");
    let _ = GPU_INFO.set(GpuRuntimeInfo {
        adapter_name: info.name.clone(),
        backend: format!("{:?}", info.backend),
        device_type: format!("{:?}", info.device_type),
        driver: info.driver.clone(),
        driver_info: info.driver_info.clone(),
        is_software_adapter: is_software,
    });
}

pub fn record_gpu_error(reason: String) {
    let _ = GPU_INIT_ERROR.set(reason);
}

pub fn gpu_runtime_info() -> Option<&'static GpuRuntimeInfo> {
    GPU_INFO.get()
}

pub fn gpu_init_error() -> Option<&'static str> {
    GPU_INIT_ERROR.get().map(String::as_str)
}

/// Shared handle stored in `primitive::Storage` so custom glass primitives sample
/// the live GPU backdrop snapshot rendered immediately before their layer.
#[derive(Clone, Debug)]
pub struct BackdropSnapshot {
    pub view: Arc<wgpu::TextureView>,
    pub size: (u32, u32),
    pub format: wgpu::TextureFormat,
}

const BLIT_WGSL: &str = r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_sampler: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var out: VsOut;
    let x = f32((idx << 1u) & 2u);
    let y = f32(idx & 2u);
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    out.uv = vec2<f32>(x, y);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(src_tex, src_sampler, in.uv);
}
"#;

pub(crate) struct BackdropScene {
    format: wgpu::TextureFormat,
    blit_layout: wgpu::BindGroupLayout,
    blit_sampler: wgpu::Sampler,
    blit_pipeline: wgpu::RenderPipeline,
    size: (u32, u32),
    scene_texture: Option<wgpu::Texture>,
    scene_view: Option<wgpu::TextureView>,
    snapshot_texture: Option<wgpu::Texture>,
    snapshot_view: Option<Arc<wgpu::TextureView>>,
    blit_bind_group: Option<wgpu::BindGroup>,
}

impl BackdropScene {
    pub(crate) fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("terralink.backdrop_blit.shader"),
            source: wgpu::ShaderSource::Wgsl(BLIT_WGSL.into()),
        });
        let blit_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("terralink.backdrop_blit.layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("terralink.backdrop_blit.pipeline_layout"),
            bind_group_layouts: &[&blit_layout],
            push_constant_ranges: &[],
        });
        let blit_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("terralink.backdrop_blit.pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: "vs_main",
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: "fs_main",
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
        });
        let blit_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("terralink.backdrop_blit.sampler"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        Self {
            format,
            blit_layout,
            blit_sampler,
            blit_pipeline,
            size: (0, 0),
            scene_texture: None,
            scene_view: None,
            snapshot_texture: None,
            snapshot_view: None,
            blit_bind_group: None,
        }
    }

    /// Reallocates offscreen textures only when viewport physical dimensions change.
    pub(crate) fn ensure(
        &mut self,
        device: &wgpu::Device,
        width: u32,
        height: u32,
        storage: &mut primitive::Storage,
    ) {
        let width = width.max(1);
        let height = height.max(1);
        if self.size != (width, height) || self.scene_texture.is_none() {
            let extent = wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            };
            let scene = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("terralink.backdrop.scene"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let scene_view = scene.create_view(&wgpu::TextureViewDescriptor::default());
            let snapshot = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("terralink.backdrop.snapshot"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.format,
                usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let snapshot_view = Arc::new(snapshot.create_view(&wgpu::TextureViewDescriptor::default()));
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("terralink.backdrop_blit.bg"),
                layout: &self.blit_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&scene_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.blit_sampler),
                    },
                ],
            });
            self.size = (width, height);
            self.scene_texture = Some(scene);
            self.scene_view = Some(scene_view);
            self.snapshot_texture = Some(snapshot);
            self.snapshot_view = Some(snapshot_view);
            self.blit_bind_group = Some(bind_group);
        }

        if let Some(view) = &self.snapshot_view {
            storage.store(BackdropSnapshot {
                view: Arc::clone(view),
                size: self.size,
                format: self.format,
            });
        }
    }

    pub(crate) fn scene_view(&self) -> Option<&wgpu::TextureView> {
        self.scene_view.as_ref()
    }

    pub(crate) fn snapshot(&self, encoder: &mut wgpu::CommandEncoder) {
        if let (Some(src), Some(dst)) = (&self.scene_texture, &self.snapshot_texture) {
            let (width, height) = self.size;
            encoder.copy_texture_to_texture(
                src.as_image_copy(),
                dst.as_image_copy(),
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
        }
    }

    pub(crate) fn blit_to_frame(&self, encoder: &mut wgpu::CommandEncoder, frame: &wgpu::TextureView) {
        let Some(bg) = &self.blit_bind_group else {
            return;
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("terralink.backdrop_blit.pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: frame,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_pipeline(&self.blit_pipeline);
        pass.set_bind_group(0, bg, &[]);
        pass.draw(0..3, 0..1);
    }
}
