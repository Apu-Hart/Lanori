//! Live GPU liquid-glass and separable Gaussian blur renderer for Iced WGPU
//!
//! Pipeline constraints:
//! - Stay fully on GPU, no full-window screenshots, CPU blur, or VRAM readbacks
//! - Compile WGSL pipelines once, cache 1/4-res ping-pong textures in `iced_wgpu::primitive::Storage` and rebuild only on resize
//! - Use a single `@group(0)` per pass to stay within `max_bind_groups = 2`
//! - Sample `iced_wgpu::BackdropSnapshot` directly, run separable H+V Gaussian blur, then composite glass or modal frost
//! - Fall back to a lightweight translucent surface on Tiny-Skia

use bytemuck::{Pod, Zeroable};
use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer::{self, Quad};
use iced::advanced::widget::{Operation, Tree, Widget};
use iced::advanced::{Clipboard, Shell, overlay};
use iced::{
    Background, Border, Color, Element, Event, Length, Point, Rectangle, Size, Theme, Vector,
    mouse, window,
};
use iced_wgpu::graphics::Viewport;
use iced_wgpu::primitive::{Primitive, Renderer as PrimitiveRenderer, Storage};
use iced_wgpu::{BackdropSnapshot, wgpu};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::ui::{appearance::Visual, motion::approach};

mod focus;
pub(crate) use focus::FocusRegions;

const GLASS_SLOTS: usize = 16;
const ROOM_PANEL_SLOT: usize = 15;
const TITLE_SLOT: usize = 4;
const SKIN_NOTICE_SLOT: usize = 10;
const SETTINGS_SLOT: usize = 11;
const SETTINGS_FIRST_SLOT: usize = 12;
const SETTINGS_SECOND_SLOT: usize = 13;
const SETTINGS_MENU_SLOT: usize = 14;
pub(crate) const THEME_SLOT: usize = 5;

/// Full-window ambient field, flowing ribbons, and pointer glow shader
const AMBIENT_WGSL: &str = r#"
struct Uniforms {
    resolution: vec2<f32>,
    is_srgb: f32,
    phase: f32,
    pointer: vec2<f32>,
    intensity: f32,
    flow: f32,
    glow: vec4<f32>,
    night: vec4<f32>,
    sky: vec4<f32>,
    ribbon: vec4<f32>,
    haze: vec4<f32>,
}

@group(0) @binding(0) var<uniform> u: Uniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

fn srgb_ch_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn to_target_space(col: vec3<f32>, is_srgb: f32) -> vec3<f32> {
    if is_srgb > 0.5 {
        return vec3<f32>(
            srgb_ch_to_linear(col.r),
            srgb_ch_to_linear(col.g),
            srgb_ch_to_linear(col.b),
        );
    }
    return col;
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
    let uv = in.uv;
    let base = mix(u.night.rgb, u.sky.rgb, 1.0 - uv.y);
    let x = uv.x;
    let warp = x + 0.15 * sin(uv.y * 4.0 + u.phase);
    let wave = sin(warp * 4.8 + u.phase);
    let blue_y = uv.y - (0.43 + 0.19 * wave - x * 0.10);
    let violet_y = uv.y - (0.65 + 0.16 * sin(x * 5.8 - u.phase + 0.8 + 0.68 * wave));
    let blue = exp(-blue_y * blue_y * 44.0) * (1.0 - x * 0.52);
    let violet = exp(-violet_y * violet_y * 84.0) * smoothstep(0.12, 0.92, x);
    let pink_y = violet_y + 0.09;
    let pink = exp(-pink_y * pink_y * 133.0) * smoothstep(0.54, 1.0, x);
    let ribbons = u.ribbon.rgb * blue * 0.66
        + u.haze.rgb * violet * 0.76
        + mix(u.ribbon.rgb, u.haze.rgb, 0.8) * pink * 0.32;
    let pointer_dist = (uv - u.pointer) * vec2<f32>(u.resolution.x / max(u.resolution.y, 1.0), 1.0);
    let spotlight = exp(-dot(pointer_dist, pointer_dist) * 15.0) * u.intensity;
    let col = base + ribbons * u.flow + u.glow.rgb * spotlight * 0.22;

    // Ordered 1-LSB micro-dither to prevent 8-bit gradient banding
    let p = in.pos.xy;
    let dither = (fract(sin(dot(p, vec2<f32>(12.9898, 78.233))) * 43758.5453) - 0.5) / 255.0;
    let srgb_col = clamp(col + vec3<f32>(dither), vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(to_target_space(srgb_col, u.is_srgb), 1.0);
}
"#;

/// 4-tap bilinear Kawase downsample to remove undersampling grid artifacts before blur
const DOWNSAMPLE_WGSL: &str = r#"
struct DownUniforms {
    half_texel: vec2<f32>,
    _pad: vec2<f32>,
}

@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_sampler: sampler;
@group(0) @binding(2) var<uniform> u: DownUniforms;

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
    let o = u.half_texel;
    let c0 = textureSample(src_tex, src_sampler, clamp(in.uv + vec2<f32>(-o.x, -o.y), vec2<f32>(0.001), vec2<f32>(0.999))).rgb;
    let c1 = textureSample(src_tex, src_sampler, clamp(in.uv + vec2<f32>( o.x, -o.y), vec2<f32>(0.001), vec2<f32>(0.999))).rgb;
    let c2 = textureSample(src_tex, src_sampler, clamp(in.uv + vec2<f32>(-o.x,  o.y), vec2<f32>(0.001), vec2<f32>(0.999))).rgb;
    let c3 = textureSample(src_tex, src_sampler, clamp(in.uv + vec2<f32>( o.x,  o.y), vec2<f32>(0.001), vec2<f32>(0.999))).rgb;
    return vec4<f32>((c0 + c1 + c2 + c3) * 0.25, 1.0);
}
"#;

/// 9-tap separable Gaussian blur on the prefiltered 1/4-res target
const BLUR_WGSL: &str = r#"
struct BlurUniforms {
    texel_step: vec2<f32>,
    radius_scale: f32,
    _pad: f32,
}

@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_sampler: sampler;
@group(0) @binding(2) var<uniform> u: BlurUniforms;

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
    let step_uv = u.texel_step * u.radius_scale;
    // Continuous bilinear-paired Gaussian weights (zero stride gaps)
    var acc = textureSample(src_tex, src_sampler, in.uv).rgb * 0.204164;
    let o1 = step_uv * 1.407333;
    let o2 = step_uv * 3.294215;
    acc = acc + textureSample(src_tex, src_sampler, clamp(in.uv + o1, vec2<f32>(0.001), vec2<f32>(0.999))).rgb * 0.304005;
    acc = acc + textureSample(src_tex, src_sampler, clamp(in.uv - o1, vec2<f32>(0.001), vec2<f32>(0.999))).rgb * 0.304005;
    acc = acc + textureSample(src_tex, src_sampler, clamp(in.uv + o2, vec2<f32>(0.001), vec2<f32>(0.999))).rgb * 0.093913;
    acc = acc + textureSample(src_tex, src_sampler, clamp(in.uv - o2, vec2<f32>(0.001), vec2<f32>(0.999))).rgb * 0.093913;
    return vec4<f32>(acc, 1.0);
}
"#;

/// Liquid-glass composite shader:
/// - `mode == 0`: rounded glass capsule with SDF AA, subtle edge refraction, specular stroke, and live blur
/// - `mode == 1`: full-window progressive Gaussian blur and frosted scrim for modals
const GLASS_COMPOSITE_WGSL: &str = r#"
struct GlassUniforms {
    viewport_size: vec2<f32>,
    rect_origin: vec2<f32>,
    rect_size: vec2<f32>,
    corner_radius: f32,
    progress: f32,
    tint_rgba: vec4<f32>,
    mode: f32,
    scale_factor: f32,
    refraction_strength: f32,
    rotation: f32,
    surface: vec4<f32>,
}

@group(0) @binding(0) var sharp_tex: texture_2d<f32>;
@group(0) @binding(1) var blur_tex: texture_2d<f32>;
@group(0) @binding(2) var linear_sampler: sampler;
@group(0) @binding(3) var<uniform> u: GlassUniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var out: VsOut;
    let x = f32((idx << 1u) & 2u);
    let y = f32(idx & 2u);
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    return out;
}

fn sd_rounded_box(p: vec2<f32>, half_size: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - half_size + vec2<f32>(r, r);
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let frag_px = in.pos.xy;
    let uv = clamp(frag_px / max(u.viewport_size, vec2<f32>(1.0)), vec2<f32>(0.001), vec2<f32>(0.999));

    if u.mode > 1.5 {
        let sharp = textureSample(sharp_tex, linear_sampler, uv).rgb;
        let distance = sd_rounded_box(
            frag_px - u.rect_origin - u.rect_size * 0.5,
            u.rect_size * 0.5,
            u.corner_radius
        );
        let mask = smoothstep(-1.0, 5.0, distance / max(u.scale_factor, 1.0));
        let luminance = dot(sharp, vec3<f32>(0.2126, 0.7152, 0.0722));
        let grey = vec3<f32>(luminance * 0.54 + 0.024);
        return vec4<f32>(mix(sharp, grey, mask * u.progress), 1.0);
    }

    if u.mode > 0.5 {
        // Modal backdrop: progressive GPU Gaussian blur + frosted tint
        let p = clamp(u.progress, 0.0, 1.0);
        let sharp = textureSample(sharp_tex, linear_sampler, uv).rgb;
        let blurred = textureSample(blur_tex, linear_sampler, uv).rgb;
        let base = mix(sharp, blurred, p);
        let tint_alpha = clamp(u.tint_rgba.a * p, 0.0, 0.92);
        let final_rgb = mix(base, u.tint_rgba.rgb, tint_alpha);
        return vec4<f32>(final_rgb, 1.0);
    }

    // Capsule Liquid Glass (Dock / About pill)
    let half_sz = u.rect_size * 0.5;
    let delta = frag_px - u.rect_origin - half_sz;
    let c = cos(u.rotation);
    let s = sin(u.rotation);
    let rel = vec2<f32>(c * delta.x + s * delta.y, -s * delta.x + c * delta.y);
    let dist = sd_rounded_box(rel, half_sz, u.corner_radius);

    // Smooth 1px anti-aliased silhouette mask
    let mask = clamp(0.5 - dist, 0.0, 1.0);
    if mask <= 0.001 {
        discard;
    }

    // Restrained iOS 26/27 lens refraction near glass bevel
    let rim_band = 10.0 * u.scale_factor;
    let edge = clamp(1.0 + dist / max(rim_band, 1.0), 0.0, 1.0);
    let warp = edge * edge * u.refraction_strength;
    let offset_px = -delta * warp;
    let sample_uv = clamp((frag_px + offset_px) / max(u.viewport_size, vec2<f32>(1.0)), vec2<f32>(0.001), vec2<f32>(0.999));

    let blurred = textureSample(blur_tex, linear_sampler, sample_uv).rgb;
    let refracted = textureSample(sharp_tex, linear_sampler, sample_uv).rgb;
    let glass_base = mix(refracted, blurred, u.progress);

    // Luminous top-left specular bevel highlight + subtle crisp inner edge stroke
    let top_light = clamp(1.0 - ((rel.y + half_sz.y) / max(u.rect_size.y, 1.0)), 0.0, 1.0);
    let border_band = smoothstep(-1.5 * u.scale_factor, 0.0, dist);
    let outer_rim = smoothstep(-0.9 * u.scale_factor, 0.0, dist) * (1.0 - top_light * 0.65);
    let specular = (pow(edge, 4.0) * (0.16 + top_light * 0.24)) + border_band * (0.30 + top_light * 0.26);

    let frosted = mix(glass_base, u.tint_rgba.rgb, u.tint_rgba.a);
    let lit = mix(frosted, mix(vec3<f32>(1.0), u.tint_rgba.rgb, 0.20), clamp(specular * u.surface.y, 0.0, 0.32));
    // Subtle dark-glass bottom/side contour hairline so capsule floats cleanly on light backdrop
    let contoured = mix(lit, lit * 0.88, outer_rim * 0.32);
    return vec4<f32>(contoured, mask * u.surface.x);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct AmbientUniforms {
    resolution: [f32; 2],
    is_srgb: f32,
    phase: f32,
    pointer: [f32; 2],
    intensity: f32,
    flow: f32,
    glow: [f32; 4],
    night: [f32; 4],
    sky: [f32; 4],
    ribbon: [f32; 4],
    haze: [f32; 4],
}

fn srgb_to_linear_channel(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn pack_tint(color: Color, is_srgb: bool) -> [f32; 4] {
    if is_srgb {
        [
            srgb_to_linear_channel(color.r),
            srgb_to_linear_channel(color.g),
            srgb_to_linear_channel(color.b),
            color.a,
        ]
    } else {
        [color.r, color.g, color.b, color.a]
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct BlurUniforms {
    texel_step: [f32; 2],
    radius_scale: f32,
    _pad: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GlassUniforms {
    viewport_size: [f32; 2],
    rect_origin: [f32; 2],
    rect_size: [f32; 2],
    corner_radius: f32,
    progress: f32,
    tint_rgba: [f32; 4],
    mode: f32,
    scale_factor: f32,
    refraction_strength: f32,
    rotation: f32,
    surface: [f32; 4],
}

/// Resident GPU cache for the ambient background shader
struct AmbientPipeline {
    pipeline: wgpu::RenderPipeline,
    uniform_buf: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

impl AmbientPipeline {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lanori.ambient.shader"),
            source: wgpu::ShaderSource::Wgsl(AMBIENT_WGSL.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("lanori.ambient.layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("lanori.ambient.pipeline_layout"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("lanori.ambient.pipeline"),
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
        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("lanori.ambient.uniforms"),
            size: std::mem::size_of::<AmbientUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lanori.ambient.bg"),
            layout: &layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buf.as_entire_binding(),
            }],
        });
        Self {
            pipeline,
            uniform_buf,
            bind_group,
        }
    }
}

/// Shared pyramid downsample, separable blur, and glass composite cache, rebuilt only on resize
struct GlassPipelineCache {
    format: wgpu::TextureFormat,
    sampler: wgpu::Sampler,
    blur_layout: wgpu::BindGroupLayout,
    downsample_pipeline: wgpu::RenderPipeline,
    blur_pipeline: wgpu::RenderPipeline,
    down_half_uniform: wgpu::Buffer,
    down_quarter_uniform: wgpu::Buffer,
    // Separate blur uniforms by role: [0] Dock glass, [1] modal backdrop
    blur_h_uniforms: [wgpu::Buffer; 2],
    blur_v_uniforms: [wgpu::Buffer; 2],

    composite_layout: wgpu::BindGroupLayout,
    composite_pipeline: wgpu::RenderPipeline,

    // Per-region uniform slots within a frame so draws do not overwrite each other
    slot_uniforms: [wgpu::Buffer; GLASS_SLOTS],
    slot_bind_groups: Option<[wgpu::BindGroup; GLASS_SLOTS]>,

    // Cached 1/2 downsample and 1/4 ping-pong blur textures and bind groups
    full_size: (u32, u32),
    blur_size: (u32, u32),
    last_snapshot_ptr: usize,
    half_tex: Option<wgpu::Texture>,
    half_view: Option<wgpu::TextureView>,
    ping_tex: Option<wgpu::Texture>,
    ping_view: Option<wgpu::TextureView>,
    pong_tex: Option<wgpu::Texture>,
    pong_view: Option<wgpu::TextureView>,
    bg_down_half: Option<wgpu::BindGroup>,
    bg_down_quarter: Option<wgpu::BindGroup>,
    bg_blur_h: Option<[wgpu::BindGroup; 2]>,
    bg_blur_v: Option<[wgpu::BindGroup; 2]>,
}

impl GlassPipelineCache {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("lanori.glass.linear_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let down_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lanori.glass.down_shader"),
            source: wgpu::ShaderSource::Wgsl(DOWNSAMPLE_WGSL.into()),
        });
        let blur_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lanori.glass.blur_shader"),
            source: wgpu::ShaderSource::Wgsl(BLUR_WGSL.into()),
        });
        let blur_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("lanori.glass.blur_layout"),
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
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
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
        let blur_pipe_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("lanori.glass.blur_pipe_layout"),
            bind_group_layouts: &[&blur_layout],
            push_constant_ranges: &[],
        });
        let downsample_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("lanori.glass.down_pipeline"),
            layout: Some(&blur_pipe_layout),
            vertex: wgpu::VertexState {
                module: &down_shader,
                entry_point: "vs_main",
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &down_shader,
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
        let blur_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("lanori.glass.blur_pipeline"),
            layout: Some(&blur_pipe_layout),
            vertex: wgpu::VertexState {
                module: &blur_shader,
                entry_point: "vs_main",
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &blur_shader,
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

        let comp_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lanori.glass.composite_shader"),
            source: wgpu::ShaderSource::Wgsl(GLASS_COMPOSITE_WGSL.into()),
        });
        let composite_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("lanori.glass.composite_layout"),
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
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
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
        let comp_pipe_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("lanori.glass.comp_pipe_layout"),
            bind_group_layouts: &[&composite_layout],
            push_constant_ranges: &[],
        });
        let composite_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("lanori.glass.composite_pipeline"),
            layout: Some(&comp_pipe_layout),
            vertex: wgpu::VertexState {
                module: &comp_shader,
                entry_point: "vs_main",
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &comp_shader,
                entry_point: "fs_main",
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
        });

        let make_buf = |label, size| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: size as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };

        let down_half_uniform = make_buf(
            "lanori.glass.down_half_u",
            std::mem::size_of::<BlurUniforms>(),
        );
        let down_quarter_uniform = make_buf(
            "lanori.glass.down_quarter_u",
            std::mem::size_of::<BlurUniforms>(),
        );
        let blur_h_uniforms = [
            make_buf(
                "lanori.glass.blur_h_dock",
                std::mem::size_of::<BlurUniforms>(),
            ),
            make_buf(
                "lanori.glass.blur_h_modal",
                std::mem::size_of::<BlurUniforms>(),
            ),
        ];
        let blur_v_uniforms = [
            make_buf(
                "lanori.glass.blur_v_dock",
                std::mem::size_of::<BlurUniforms>(),
            ),
            make_buf(
                "lanori.glass.blur_v_modal",
                std::mem::size_of::<BlurUniforms>(),
            ),
        ];
        let slot_uniforms = std::array::from_fn(|_| {
            make_buf("lanori.glass.surface", std::mem::size_of::<GlassUniforms>())
        });

        Self {
            format,
            sampler,
            blur_layout,
            downsample_pipeline,
            blur_pipeline,
            down_half_uniform,
            down_quarter_uniform,
            blur_h_uniforms,
            blur_v_uniforms,
            composite_layout,
            composite_pipeline,
            slot_uniforms,
            slot_bind_groups: None,
            full_size: (0, 0),
            blur_size: (0, 0),
            last_snapshot_ptr: 0,
            half_tex: None,
            half_view: None,
            ping_tex: None,
            ping_view: None,
            pong_tex: None,
            pong_view: None,
            bg_down_half: None,
            bg_down_quarter: None,
            bg_blur_h: None,
            bg_blur_v: None,
        }
    }

    fn ensure_targets(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        snapshot: &BackdropSnapshot,
    ) {
        let snap_ptr = Arc::as_ptr(&snapshot.view) as usize;
        if self.full_size == snapshot.size
            && self.last_snapshot_ptr == snap_ptr
            && self.ping_view.is_some()
        {
            return;
        }
        let hw = (snapshot.size.0 / 2).max(1);
        let hh = (snapshot.size.1 / 2).max(1);
        let bw = (snapshot.size.0 / 4).max(1);
        let bh = (snapshot.size.1 / 4).max(1);
        if super::diagnostics::perf_enabled() {
            let pixel_bytes = self.format.block_copy_size(None).unwrap_or(0) as u64;
            super::diagnostics::record_event("glass_target_layout", serde_json::json!({
                "physical_size": snapshot.size, "format": format!("{:?}", self.format),
                "scene_and_snapshot_bytes": 2 * u64::from(snapshot.size.0) * u64::from(snapshot.size.1) * pixel_bytes,
                "blur_texture_bytes": (u64::from(hw) * u64::from(hh) + 2 * u64::from(bw) * u64::from(bh)) * pixel_bytes,
            }));
        }
        let make_rt = |label, w, h| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
        };
        let half = make_rt("lanori.glass.down_half", hw, hh);
        let half_view = half.create_view(&wgpu::TextureViewDescriptor::default());
        let ping = make_rt("lanori.glass.blur_ping", bw, bh);
        let ping_view = ping.create_view(&wgpu::TextureViewDescriptor::default());
        let pong = make_rt("lanori.glass.blur_pong", bw, bh);
        let pong_view = pong.create_view(&wgpu::TextureViewDescriptor::default());

        let half_u = BlurUniforms {
            texel_step: [
                1.0 / (snapshot.size.0 as f32),
                1.0 / (snapshot.size.1 as f32),
            ],
            radius_scale: 0.0,
            _pad: 0.0,
        };
        let quarter_u = BlurUniforms {
            texel_step: [1.0 / (hw as f32), 1.0 / (hh as f32)],
            radius_scale: 0.0,
            _pad: 0.0,
        };
        queue.write_buffer(&self.down_half_uniform, 0, bytemuck::bytes_of(&half_u));
        queue.write_buffer(
            &self.down_quarter_uniform,
            0,
            bytemuck::bytes_of(&quarter_u),
        );

        let make_blur_bg = |label, view: &wgpu::TextureView, buf: &wgpu::Buffer| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout: &self.blur_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: buf.as_entire_binding(),
                    },
                ],
            })
        };
        let bg_down_half = make_blur_bg(
            "lanori.glass.bg_down_half",
            &snapshot.view,
            &self.down_half_uniform,
        );
        let bg_down_quarter = make_blur_bg(
            "lanori.glass.bg_down_quarter",
            &half_view,
            &self.down_quarter_uniform,
        );
        let bg_blur_h = [
            make_blur_bg(
                "lanori.glass.bg_blur_h_dock",
                &pong_view,
                &self.blur_h_uniforms[0],
            ),
            make_blur_bg(
                "lanori.glass.bg_blur_h_modal",
                &pong_view,
                &self.blur_h_uniforms[1],
            ),
        ];
        let bg_blur_v = [
            make_blur_bg(
                "lanori.glass.bg_blur_v_dock",
                &ping_view,
                &self.blur_v_uniforms[0],
            ),
            make_blur_bg(
                "lanori.glass.bg_blur_v_modal",
                &ping_view,
                &self.blur_v_uniforms[1],
            ),
        ];

        let make_slot_bg = |buf: &wgpu::Buffer| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("lanori.glass.comp_bg"),
                layout: &self.composite_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&snapshot.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&pong_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: buf.as_entire_binding(),
                    },
                ],
            })
        };

        let slot_bgs = std::array::from_fn(|index| make_slot_bg(&self.slot_uniforms[index]));

        self.full_size = snapshot.size;
        self.blur_size = (bw, bh);
        self.last_snapshot_ptr = snap_ptr;
        self.half_tex = Some(half);
        self.half_view = Some(half_view);
        self.ping_tex = Some(ping);
        self.ping_view = Some(ping_view);
        self.pong_tex = Some(pong);
        self.pong_view = Some(pong_view);
        self.bg_down_half = Some(bg_down_half);
        self.bg_down_quarter = Some(bg_down_quarter);
        self.bg_blur_h = Some(bg_blur_h);
        self.bg_blur_v = Some(bg_blur_v);
        self.slot_bind_groups = Some(slot_bgs);
    }
}

#[derive(Debug)]
struct AmbientPrimitive {
    phase: f32,
    pointer: Point,
    intensity: f32,
    flow: bool,
    reveal: f32,
    visual: Visual,
}

impl Primitive for AmbientPrimitive {
    fn requires_backdrop(&self) -> bool { false }

    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        storage: &mut Storage,
        _bounds: &Rectangle,
        viewport: &Viewport,
    ) {
        if !storage.has::<AmbientPipeline>() {
            storage.store(AmbientPipeline::new(device, format));
        }
        let pipe = storage.get::<AmbientPipeline>().expect("ambient pipeline");
        let sz = viewport.physical_size();
        let u = AmbientUniforms {
            resolution: [sz.width as f32, sz.height as f32],
            is_srgb: if format.is_srgb() { 1.0 } else { 0.0 },
            phase: self.phase,
            pointer: [self.pointer.x, self.pointer.y],
            intensity: self.intensity,
            flow: f32::from(self.flow) * self.reveal,
            glow: pack_tint(self.visual.glow, false),
            night: pack_tint(self.visual.night, false),
            sky: pack_tint(
                crate::ui::appearance::mix(self.visual.night, self.visual.sky, self.reveal), false,
            ),
            ribbon: pack_tint(self.visual.ribbon, false),
            haze: pack_tint(self.visual.haze, false),
        };
        queue.write_buffer(&pipe.uniform_buf, 0, bytemuck::bytes_of(&u));
    }

    fn render(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        storage: &Storage,
        target: &wgpu::TextureView,
        _clip_bounds: &Rectangle<u32>,
    ) {
        let Some(pipe) = storage.get::<AmbientPipeline>() else {
            return;
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("lanori.ambient.pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        // Skip fractional DPI scissor alignment on full-window fill to prevent 1px edge seams
        pass.set_pipeline(&pipe.pipeline);
        pass.set_bind_group(0, &pipe.bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
}

#[derive(Clone, Copy, Debug)]
enum GlassKind {
    DockCapsule {
        slot: usize,
        corner_radius: f32,
        run_blur: bool,
        blend: f32,
        shape: GlassShape,
    },
    ModalBackdrop {
        progress: f32,
        red: bool,
    },
    Spotlight {
        hole: Rectangle,
        radius: f32,
        progress: f32,
    },
}

#[derive(Debug, Clone, Copy)]
struct GlassShape {
    inset: Vector,
    rotation: f32,
    scale: f32,
    opacity: f32,
}

impl Default for GlassShape {
    fn default() -> Self {
        Self { inset: Vector::ZERO, rotation: 0.0, scale: 1.0, opacity: 1.0 }
    }
}

impl GlassShape {
    fn bounds(self, bounds: Rectangle) -> Rectangle {
        let width = (bounds.width - self.inset.x).max(1.0);
        let height = (bounds.height - self.inset.y).max(1.0);
        let (sin, cos) = self.rotation.sin_cos();
        let scale = self.scale
            .min(bounds.width / (width * cos.abs() + height * sin.abs()))
            .min(bounds.height / (height * cos.abs() + width * sin.abs()));
        let width = width * scale;
        let height = height * scale;
        Rectangle {
            x: bounds.x + (bounds.width - width) * 0.5,
            y: bounds.y + (bounds.height - height) * 0.5,
            width,
            height,
        }
    }
}

#[derive(Debug)]
struct GlassPrimitive {
    kind: GlassKind,
    tint: Color,
    blur_scale: f32,
}

impl Primitive for GlassPrimitive {
    fn requires_backdrop(&self) -> bool {
        !matches!(self.kind, GlassKind::DockCapsule { slot, .. }
            if matches!(slot, 0 | 1 | THEME_SLOT | 7 | 8 | SKIN_NOTICE_SLOT | SETTINGS_SLOT | SETTINGS_FIRST_SLOT | SETTINGS_SECOND_SLOT | ROOM_PANEL_SLOT))
    }

    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        storage: &mut Storage,
        bounds: &Rectangle,
        viewport: &Viewport,
    ) {
        let Some(snapshot) = storage.get::<BackdropSnapshot>().cloned() else {
            return;
        };
        if !storage.has::<GlassPipelineCache>() {
            storage.store(GlassPipelineCache::new(device, format));
        }
        let cache = storage
            .get_mut::<GlassPipelineCache>()
            .expect("glass pipeline cache");
        cache.ensure_targets(device, queue, &snapshot);

        let phys = viewport.physical_size();
        let sf = viewport.scale_factor() as f32;
        let (bw, bh) = cache.blur_size;
        let (run_blur, blur_role) = match self.kind {
            GlassKind::DockCapsule { run_blur, .. } => (run_blur, 0usize),
            GlassKind::ModalBackdrop { .. } => (true, 1usize),
            GlassKind::Spotlight { .. } => (false, 1usize),
        };
        if run_blur {
            let h_u = BlurUniforms {
                texel_step: [1.0 / (bw as f32), 0.0],
                radius_scale: self.blur_scale,
                _pad: 0.0,
            };
            let v_u = BlurUniforms {
                texel_step: [0.0, 1.0 / (bh as f32)],
                radius_scale: self.blur_scale,
                _pad: 0.0,
            };
            queue.write_buffer(
                &cache.blur_h_uniforms[blur_role],
                0,
                bytemuck::bytes_of(&h_u),
            );
            queue.write_buffer(
                &cache.blur_v_uniforms[blur_role],
                0,
                bytemuck::bytes_of(&v_u),
            );
        }

        let (slot, mode, radius, progress, refract, shape) = match self.kind {
            GlassKind::DockCapsule {
                slot,
                corner_radius,
                blend,
                shape,
                ..
            } => (
                slot,
                0.0,
                corner_radius * sf,
                blend,
                match slot {
                    TITLE_SLOT => 0.105,
                    SETTINGS_SLOT | SETTINGS_FIRST_SLOT | SETTINGS_SECOND_SLOT
                    | SETTINGS_MENU_SLOT | ROOM_PANEL_SLOT => 0.045,
                    _ => 0.10 + 0.07 * blend,
                },
                shape,
            ),
            GlassKind::ModalBackdrop { progress, .. } => {
                (2, 1.0, 0.0, progress.clamp(0.0, 1.0), 0.0, GlassShape::default())
            }
            GlassKind::Spotlight { radius, progress, .. } => (2, 2.0, radius * sf, progress, 0.0, GlassShape::default()),
        };
        let area = match self.kind {
            GlassKind::Spotlight { hole, .. } => hole,
            GlassKind::DockCapsule { .. } => shape.bounds(*bounds),
            _ => *bounds,
        };
        let u = GlassUniforms {
            viewport_size: [phys.width as f32, phys.height as f32],
            rect_origin: [area.x * sf, area.y * sf],
            rect_size: [area.width * sf, area.height * sf],
            corner_radius: radius,
            progress,
            tint_rgba: pack_tint(self.tint, format.is_srgb()),
            mode,
            scale_factor: sf,
            refraction_strength: refract,
            rotation: shape.rotation,
            surface: [
                shape.opacity,
                match slot {
                    TITLE_SLOT => 0.31,
                    SKIN_NOTICE_SLOT => 0.72,
                    _ => 0.48,
                },
                0.0,
                0.0,
            ],
        };
        queue.write_buffer(&cache.slot_uniforms[slot], 0, bytemuck::bytes_of(&u));
    }

    fn render(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        storage: &Storage,
        target: &wgpu::TextureView,
        clip_bounds: &Rectangle<u32>,
    ) {
        let Some(cache) = storage.get::<GlassPipelineCache>() else {
            return;
        };
        let (
            Some(half_view),
            Some(ping_view),
            Some(pong_view),
            Some(bg_dh),
            Some(bg_dq),
            Some(bg_h),
            Some(bg_v),
            Some(slot_bgs),
        ) = (
            &cache.half_view,
            &cache.ping_view,
            &cache.pong_view,
            &cache.bg_down_half,
            &cache.bg_down_quarter,
            &cache.bg_blur_h,
            &cache.bg_blur_v,
            &cache.slot_bind_groups,
        )
        else {
            return;
        };

        let (slot, run_blur, blur_role) = match self.kind {
            GlassKind::DockCapsule { slot, run_blur, .. } => (slot, run_blur, 0usize),
            GlassKind::ModalBackdrop { .. } => (2, true, 1usize),
            GlassKind::Spotlight { .. } => (2, false, 1usize),
        };

        // Run two-level pyramid downsample (1/2 -> 1/4), then H+V separable Gaussian blur
        if run_blur {
            let run_pass = |encoder: &mut wgpu::CommandEncoder, label, view, pipe, bg| {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some(label),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view,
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
                pass.set_pipeline(pipe);
                pass.set_bind_group(0, bg, &[]);
                pass.draw(0..3, 0..1);
            };
            run_pass(
                encoder,
                "lanori.glass.down_half",
                half_view,
                &cache.downsample_pipeline,
                bg_dh,
            );
            run_pass(
                encoder,
                "lanori.glass.down_quarter",
                pong_view,
                &cache.downsample_pipeline,
                bg_dq,
            );
            run_pass(
                encoder,
                "lanori.glass.blur_h",
                ping_view,
                &cache.blur_pipeline,
                &bg_h[blur_role],
            );
            run_pass(
                encoder,
                "lanori.glass.blur_v",
                pong_view,
                &cache.blur_pipeline,
                &bg_v[blur_role],
            );
            // Run a second H+V blur pass on modal backdrops for a cleaner frost (｡･ω･｡)
            if blur_role == 1 {
                run_pass(
                    encoder,
                    "lanori.glass.blur_h2",
                    ping_view,
                    &cache.blur_pipeline,
                    &bg_h[blur_role],
                );
                run_pass(
                    encoder,
                    "lanori.glass.blur_v2",
                    pong_view,
                    &cache.blur_pipeline,
                    &bg_v[blur_role],
                );
            }
        }

        // Composite the glass layer directly onto the offscreen scene
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("lanori.glass.composite"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            if matches!(self.kind, GlassKind::DockCapsule { .. }) {
                pass.set_scissor_rect(
                    clip_bounds.x,
                    clip_bounds.y,
                    clip_bounds.width,
                    clip_bounds.height,
                );
            }
            pass.set_pipeline(&cache.composite_pipeline);
            pass.set_bind_group(0, &slot_bgs[slot], &[]);
            pass.draw(0..3, 0..1);
        }
    }
}

struct AmbientWidget<'a, Message> {
    content: Element<'a, Message>,
    visual: Visual,
    flow: bool,
    animate: bool,
    blocked: bool,
    reveal: f32,
}

struct AmbientState {
    pointer: Point,
    target: Option<Point>,
    intensity: f32,
    phase: f32,
    last: Instant,
    focused: bool,
    last_activity: Instant,
}

impl Default for AmbientState {
    fn default() -> Self {
        Self {
            pointer: Point::new(0.5, 0.5),
            target: None,
            intensity: 0.0,
            phase: 0.0,
            last: Instant::now(),
            focused: true,
            last_activity: Instant::now(),
        }
    }
}

pub fn ambient_backdrop<'a, Message: 'a>(
    content: Element<'a, Message>,
    visual: Visual,
    flow: bool,
    animate: bool,
    blocked: bool,
    reveal: f32,
) -> Element<'a, Message> {
    Element::new(AmbientWidget {
        content,
        visual,
        flow,
        animate,
        blocked,
        reveal,
    })
}

impl<Message> Widget<Message, Theme, iced::Renderer> for AmbientWidget<'_, Message> {
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<AmbientState>()
    }

    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(AmbientState::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(&[&self.content]);
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        op: &mut dyn Operation,
    ) {
        self.content
            .as_widget()
            .operate(&mut tree.children[0], layout, renderer, op);
    }

    fn on_event(
        &mut self,
        tree: &mut Tree,
        event: Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) -> iced::event::Status {
        let state = tree.state.downcast_mut::<AmbientState>();
        if !self.blocked
            && matches!(
                event,
                Event::Mouse(_) | Event::Keyboard(_) | Event::Touch(_)
            )
        {
            state.last_activity = Instant::now();
            if self.animate && self.flow {
                shell.request_redraw(window::RedrawRequest::NextFrame);
            }
        }
        if self.blocked {
            state.target = None;
            state.intensity = 0.0;
        }
        match event {
            Event::Mouse(mouse::Event::CursorMoved { position }) if !self.blocked => {
                let bounds = layout.bounds();
                state.target = bounds.contains(position).then(|| {
                    Point::new(
                        (position.x - bounds.x) / bounds.width.max(1.0),
                        (position.y - bounds.y) / bounds.height.max(1.0),
                    )
                });
                if !self.animate {
                    state.pointer = state.target.unwrap_or(state.pointer);
                    state.intensity = f32::from(state.target.is_some());
                }
                shell.request_redraw(window::RedrawRequest::NextFrame);
            }
            Event::Mouse(mouse::Event::CursorLeft) | Event::Window(window::Event::Unfocused) => {
                state.target = None;
                if matches!(event, Event::Window(_)) {
                    state.focused = false;
                }
                shell.request_redraw(window::RedrawRequest::NextFrame);
            }
            Event::Window(window::Event::Focused) => {
                state.focused = true;
                state.last = Instant::now();
                state.last_activity = state.last;
                shell.request_redraw(window::RedrawRequest::NextFrame);
            }
            Event::Window(window::Event::RedrawRequested(now)) => {
                let dt = now
                    .saturating_duration_since(state.last)
                    .as_secs_f32()
                    .clamp(0.004, 0.06);
                state.last = now;
                let target = state.target.unwrap_or(state.pointer);
                let intensity = f32::from(state.target.is_some());
                if self.animate {
                    state.pointer.x = approach(state.pointer.x, target.x, dt, 13.0);
                    state.pointer.y = approach(state.pointer.y, target.y, dt, 13.0);
                    state.intensity = approach(state.intensity, intensity, dt, 10.0);
                    if state.focused
                        && self.flow
                        && !self.blocked
                        && now.saturating_duration_since(state.last_activity) < Duration::from_secs(4)
                        && matches!(renderer, iced::Renderer::Primary(_))
                    {
                        state.phase = (state.phase + dt * 0.53).rem_euclid(std::f32::consts::TAU);
                        shell.request_redraw(window::RedrawRequest::At(now + Duration::from_millis(34)));
                    }
                    if state.pointer != target || state.intensity != intensity {
                        shell.request_redraw(window::RedrawRequest::At(
                            now + Duration::from_millis(16),
                        ));
                    }
                } else {
                    state.pointer = target;
                    state.intensity = intensity;
                }
            }
            _ => {}
        }
        self.content.as_widget_mut().on_event(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        )
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        offset: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, iced::Renderer>> {
        self.content
            .as_widget_mut()
            .overlay(&mut tree.children[0], layout, renderer, offset)
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let state = tree.state.downcast_ref::<AmbientState>();
        match renderer {
            iced::Renderer::Primary(wgpu_r) => {
                use iced::advanced::Renderer as _;
                wgpu_r.with_layer(bounds, |renderer| {
                    renderer.draw_primitive(
                        bounds,
                        AmbientPrimitive {
                            phase: state.phase,
                            pointer: state.pointer,
                            intensity: if self.blocked { 0.0 } else { state.intensity },
                            flow: self.flow,
                            reveal: self.reveal,
                            visual: self.visual,
                        },
                    );
                });
            }
            iced::Renderer::Secondary(skia_r) => {
                use iced::advanced::Renderer as _;
                skia_r.fill_quad(
                    Quad {
                        bounds,
                        ..Quad::default()
                    },
                    self.visual.night,
                );
                if !self.blocked && state.intensity > 0.01 {
                    let center = Point::new(
                        bounds.x + state.pointer.x * bounds.width,
                        bounds.y + state.pointer.y * bounds.height,
                    );
                    skia_r.with_layer(bounds, |renderer| {
                        for index in (1..=10).rev() {
                            let radius = 18.0 * index as f32;
                            renderer.fill_quad(
                                Quad {
                                    bounds: Rectangle::new(
                                        Point::new(center.x - radius, center.y - radius),
                                        Size::new(radius * 2.0, radius * 2.0),
                                    ),
                                    border: Border {
                                        radius: radius.into(),
                                        ..Default::default()
                                    },
                                    ..Quad::default()
                                },
                                Color {
                                    a: state.intensity * 0.018,
                                    ..self.visual.glow
                                },
                            );
                        }
                    });
                }
            }
        }
        use iced::advanced::Renderer as _;
        renderer.with_layer(bounds, |renderer| {
            self.content.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                layout,
                cursor,
                viewport,
            );
        });
    }
}

/// Live GPU liquid-glass widget, falls back to translucent frost on software backends
struct GlassWidget {
    width: Length,
    height: Length,
    kind: GlassKind,
    tint: Color,
    blur_scale: f32,
    absorb_pointer: bool,
}

/// Floating Dock glass surface sharing one GPU blur pass across pills
pub fn dock_glass_surface<'a, Message: 'a>(
    width: f32,
    height: f32,
    color: Color,
    opacity: f32,
) -> Element<'a, Message> {
    glass_surface(width, height, 22.0, color, 0.84, 0, GlassShape {
        opacity, ..GlassShape::default()
    })
}

pub fn glass_capsule<'a, Message: 'a>(
    width: f32,
    height: f32,
    corner_radius: f32,
    color: Color,
    blend: f32,
    slot: usize,
) -> Element<'a, Message> {
    glass_surface(width, height, corner_radius, color, blend, slot, GlassShape::default())
}

pub(crate) enum PageGlass {
    Room,
}

pub(crate) fn page_glass<'a, Message: 'a>(
    page: PageGlass, tint: Color, width: f32, height: f32, opacity: f32,
) -> Element<'a, Message> {
    let slot = match page {
        PageGlass::Room => ROOM_PANEL_SLOT,
    };
    glass_surface(width, height, 21.0, tint, 0.89, slot, GlassShape { opacity, ..GlassShape::default() })
}

pub(crate) enum SettingsSurface {
    First,
    Second,
    Menu,
}

pub(crate) fn settings_glass_surface<'a, Message: 'a>(
    tint: Color, surface: SettingsSurface, height: Length, opacity: f32,
) -> Element<'a, Message> {
    let (slot, radius) = match surface {
        SettingsSurface::First => (SETTINGS_FIRST_SLOT, 17.0),
        SettingsSurface::Second => (SETTINGS_SECOND_SLOT, 17.0),
        SettingsSurface::Menu => {
            let radius = match height {
                Length::Fixed(height) => (height * 0.5).min(13.0),
                _ => 13.0,
            };
            (SETTINGS_MENU_SLOT, radius)
        }
    };
    let blend = if slot == SETTINGS_MENU_SLOT { 1.0 } else { 0.86 };
    glass_surface(Length::Fill, height, radius, tint, blend, slot, GlassShape { opacity, ..GlassShape::default() })
}

pub(crate) fn skin_notice_glass<'a, Message: 'a>(
    width: f32, height: f32, tint: Color,
) -> Element<'a, Message> {
    // Title bar renders the shared Gaussian backdrop before the page
    glass_surface(width, height, 15.0, tint, 0.93, SKIN_NOTICE_SLOT, GlassShape::default())
}

pub(crate) fn title_glass_surface<'a, Message: 'a>(
    width: f32, height: f32, color: Color, opacity: f32,
) -> Element<'a, Message> {
    glass_surface(width, height, height * 0.5, color, 0.86, TITLE_SLOT, GlassShape {
        opacity, ..GlassShape::default()
    })
}

pub(crate) fn welcome_glass_surface<'a, Message: 'a>(
    size: Size, tint: Color, angle: f32, zoom: f32, opacity: f32, card: usize,
) -> Element<'a, Message> {
    glass_surface(size.width, size.height, 24.0, tint, 0.82, 7 + card, GlassShape {
        inset: Vector::new(32.0, 28.0), rotation: angle, scale: zoom, opacity,
    })
}

fn glass_surface<'a, Message: 'a>(
    width: impl Into<Length>, height: impl Into<Length>, corner_radius: f32,
    color: Color, blend: f32, slot: usize, shape: GlassShape,
) -> Element<'a, Message> {
    Element::new(GlassWidget {
        width: width.into(),
        height: height.into(),
        kind: GlassKind::DockCapsule {
            slot,
            corner_radius,
            blend,
            run_blur: matches!(slot, TITLE_SLOT | SETTINGS_MENU_SLOT),
            shape,
        },
        tint: Color {
            a: match slot {
                SKIN_NOTICE_SLOT => 0.43,
                SETTINGS_SLOT | SETTINGS_FIRST_SLOT | SETTINGS_SECOND_SLOT | ROOM_PANEL_SLOT => 0.34,
                SETTINGS_MENU_SLOT => 0.36,
                _ => 0.58,
            },
            ..color
        },
        blur_scale: if slot == SETTINGS_MENU_SLOT { 1.45 } else { 1.0 },
        absorb_pointer: false,
    })
}

/// Full-window progressive GPU blur scrim behind modal dialogs
pub fn modal_glass_backdrop<'a, Message: 'a>(progress: f32, red: bool, night: Color) -> Element<'a, Message> {
    let tint = if red {
        Color::from_rgba(0.43, 0.043, 0.084, 0.59)
    } else {
        Color { a: 0.39, ..night }
    };
    Element::new(GlassWidget {
        width: Length::Fill,
        height: Length::Fill,
        kind: GlassKind::ModalBackdrop { progress, red },
        tint,
        blur_scale: 1.0,
        absorb_pointer: true,
    })
}

pub fn spotlight_backdrop<'a, Message: 'a>(
    hole: Rectangle, radius: f32, progress: f32,
) -> Element<'a, Message> {
    Element::new(GlassWidget {
        width: Length::Fill,
        height: Length::Fill,
        kind: GlassKind::Spotlight { hole, radius, progress },
        tint: Color::TRANSPARENT,
        blur_scale: 0.0,
        absorb_pointer: false,
    })
}

impl<Message> Widget<Message, Theme, iced::Renderer> for GlassWidget {
    fn size(&self) -> Size<Length> {
        Size::new(self.width, self.height)
    }

    fn layout(
        &self,
        _tree: &mut Tree,
        _renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, self.width, self.height)
    }

    fn on_event(
        &mut self,
        _state: &mut Tree,
        event: Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &iced::Renderer,
        _clipboard: &mut dyn Clipboard,
        _shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) -> iced::event::Status {
        let captures = match self.kind {
            GlassKind::DockCapsule { .. } => {
                cursor.is_over(layout.bounds()) && matches!(event,
                    Event::Mouse(mouse::Event::ButtonPressed(_) | mouse::Event::ButtonReleased(_)
                        | mouse::Event::WheelScrolled { .. }))
            }
            _ => matches!(event, Event::Mouse(_) | Event::Touch(_)),
        };
        if self.absorb_pointer && captures {
            iced::event::Status::Captured
        } else {
            iced::event::Status::Ignored
        }
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut iced::Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let Some(clip) = bounds.intersection(viewport) else { return };
        match renderer {
            iced::Renderer::Primary(wgpu_r) => {
                use iced::advanced::Renderer as _;
                // Isolate as its own layer so `iced_wgpu` snapshots underlying text and cards first
                wgpu_r.with_layer(clip, |r| {
                    r.draw_primitive(
                        bounds,
                        GlassPrimitive {
                            kind: self.kind,
                            tint: self.tint,
                            blur_scale: self.blur_scale,
                        },
                    );
                });
            }
            iced::Renderer::Secondary(skia_r) => {
                use iced::advanced::Renderer as _;
                match self.kind {
                    GlassKind::DockCapsule { slot, corner_radius, shape, .. } => {
                        if shape.rotation != 0.0 {
                            use iced::advanced::graphics::geometry::Renderer as _;
                            use iced::widget::canvas::{Frame, Path};
                            let area = shape.bounds(bounds);
                            let mut frame = Frame::new(renderer, bounds.size());
                            frame.translate(Vector::new(bounds.width / 2.0, bounds.height / 2.0));
                            frame.rotate(shape.rotation);
                            frame.fill(
                                &Path::rounded_rectangle(Point::new(-area.width / 2.0, -area.height / 2.0), area.size(), corner_radius.into()),
                                Color { a: 0.78 * shape.opacity, ..self.tint },
                            );
                            renderer.with_translation(Vector::new(bounds.x, bounds.y), |r| {
                                r.draw_geometry(frame.into_geometry());
                            });
                            return;
                        }
                        skia_r.fill_quad(
                            Quad {
                                bounds,
                                border: Border {
                                    color: if slot == SETTINGS_MENU_SLOT {
                                        Color::TRANSPARENT
                                    } else if matches!(
                                        slot,
                                        SKIN_NOTICE_SLOT | SETTINGS_SLOT
                                            | SETTINGS_FIRST_SLOT | SETTINGS_SECOND_SLOT | ROOM_PANEL_SLOT
                                    ) {
                                        Color { a: 0.52 * shape.opacity, ..crate::ui::appearance::mix(self.tint, Color::WHITE, 0.70) }
                                    } else {
                                        let rim = crate::ui::appearance::mix(self.tint, Color::WHITE, 0.72);
                                        Color { a: 0.34 * shape.opacity, ..rim }
                                    },
                                    width: 1.0,
                                    radius: corner_radius.into(),
                                },
                                ..Quad::default()
                            },
                            Background::Color(Color {
                                a: if slot == SETTINGS_MENU_SLOT { 0.78 * shape.opacity } else { 0.92 * shape.opacity },
                                ..self.tint
                            }),
                        );
                    }
                    GlassKind::Spotlight { hole, radius, progress } => {
                        use iced::advanced::graphics::geometry::Renderer as _;
                        use iced::widget::canvas::{Fill, Path, fill};
                        let mut frame = iced::widget::canvas::Frame::new(renderer, bounds.size());
                        frame.fill(&Path::new(|path| {
                            path.rectangle(Point::ORIGIN, bounds.size());
                            path.rounded_rectangle(
                                Point::new(hole.x - bounds.x, hole.y - bounds.y),
                                hole.size(),
                                radius.into(),
                            );
                        }), Fill {
                            style: fill::Style::Solid(Color::from_rgba(0.16, 0.16, 0.17, progress * 0.78)),
                            rule: fill::Rule::EvenOdd,
                        });
                        renderer.with_translation(Vector::new(bounds.x, bounds.y), |r| {
                            r.draw_geometry(frame.into_geometry());
                        });
                    }
                    GlassKind::ModalBackdrop { progress, red } => {
                        let p = progress.clamp(0.0, 1.0);
                        let bg = if red {
                            Color::from_rgba(0.42, 0.08, 0.12, 0.56 * p)
                        } else {
                            Color { a: 0.56 * p, ..self.tint }
                        };
                        skia_r.fill_quad(
                            Quad {
                                bounds,
                                ..Quad::default()
                            },
                            Background::Color(bg),
                        );
                    }
                }
            }
        }
    }
}
