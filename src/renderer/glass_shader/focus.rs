use super::{BackdropSnapshot, Primitive, PrimitiveRenderer as _, Storage, Viewport, wgpu};
use bytemuck::{Pod, Zeroable};
use iced::advanced::{Layout, Renderer as _, Widget, layout, renderer, widget::Tree};
use iced::{Element, Length, Rectangle, Renderer, Size, Theme, mouse};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Mutex;

const REGION_LIMIT: usize = 6;
const SHADER: &str = r#"
@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;

struct Vertex {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) area: vec4<f32>,
    @location(1) @interpolate(flat) lens: vec4<f32>,
    @location(2) @interpolate(flat) gaussian_pairs: vec4<f32>,
}

@vertex
fn vs_main(
    @builtin(vertex_index) index: u32,
    @location(0) area: vec4<f32>,
    @location(1) lens: vec4<f32>,
    @location(2) gaussian_pairs: vec4<f32>,
) -> Vertex {
    var corners = array<vec2<f32>, 6>(
        vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(0.0, 1.0),
        vec2(0.0, 1.0), vec2(1.0, 0.0), vec2(1.0, 1.0),
    );
    let p = mix(area.xy - lens.ww, area.zw + lens.ww, corners[index]);
    let clip = (p / lens.xy) * vec2(2.0, -2.0) + vec2(-1.0, 1.0);
    return Vertex(vec4(clip, 0.0, 1.0), area, lens, gaussian_pairs);
}

@fragment
fn fs_main(in: Vertex) -> @location(0) vec4<f32> {
    let p = in.position.xy;
    let uv = p / in.lens.xy;
    let pair = in.gaussian_pairs;
    var taps = array<f32, 5>(-pair.y, -pair.x, 0.0, pair.x, pair.y);
    var weights = array<f32, 5>(pair.w, pair.z, in.lens.z, pair.z, pair.w);
    var blurred = vec3(0.0);
    for (var y = 0u; y < 5u; y++) {
        for (var x = 0u; x < 5u; x++) {
            let tap = uv + vec2(taps[x], taps[y]) / in.lens.xy;
            blurred += textureSampleLevel(scene, linear_sampler, tap, 0.0).rgb
                * weights[x] * weights[y];
        }
    }
    let edge = max(in.area.xy - p, p - in.area.zw);
    let mask = 1.0 - smoothstep(0.0, in.lens.w, length(max(edge, vec2(0.0))));
    let original = textureSampleLevel(scene, linear_sampler, uv, 0.0);
    return vec4(mix(original.rgb, blurred, mask), original.a);
}
"#;

#[derive(Clone, Default)]
pub(crate) struct FocusRegions(Rc<RefCell<Vec<(Rectangle, f32)>>>);

impl FocusRegions {
    pub(crate) fn record(&self, bounds: Rectangle, amount: f32) {
        let mut regions = self.0.borrow_mut();
        debug_assert!(regions.len() < REGION_LIMIT);
        if regions.len() < REGION_LIMIT {
            regions.push((bounds, amount));
        }
    }

    pub(crate) fn overlay<Message: 'static>(&self) -> Element<'static, Message> {
        Element::new(self.clone())
    }
}

impl<Message> Widget<Message, Theme, Renderer> for FocusRegions {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(&self, _: &mut Tree, _: &Renderer, limits: &layout::Limits) -> layout::Node {
        layout::Node::new(limits.max())
    }

    fn draw(
        &self,
        _: &Tree,
        renderer: &mut Renderer,
        _: &Theme,
        _: &renderer::Style,
        layout: Layout<'_>,
        _: mouse::Cursor,
        _: &Rectangle,
    ) {
        let regions = self.0.take();
        if regions.is_empty() {
            return;
        }
        if let Renderer::Primary(renderer) = renderer {
            let bounds = layout.bounds();
            renderer.with_layer(bounds, |renderer| {
                renderer.draw_primitive(
                    bounds,
                    FocusPrimitive {
                        regions,
                        bind_group: Mutex::new(None),
                    },
                );
            });
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Region {
    area: [f32; 4],
    lens: [f32; 4],
    gaussian_pairs: [f32; 4],
}

struct FocusPipeline {
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    instances: wgpu::Buffer,
}

impl FocusPipeline {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("startup focus"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("startup focus"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: "vs_main",
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Region>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x4],
                }],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: "fs_main",
                targets: &[Some(format.into())],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let instances = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("startup focus regions"),
            size: (REGION_LIMIT * std::mem::size_of::<Region>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            pipeline,
            sampler,
            instances,
        }
    }
}

#[derive(Debug)]
struct FocusPrimitive {
    regions: Vec<(Rectangle, f32)>,
    bind_group: Mutex<Option<wgpu::BindGroup>>,
}

fn gaussian_taps(sigma: f32) -> (f32, [f32; 4]) {
    let weight = |x: f32| (-0.5 * (x / sigma).powi(2)).exp();
    let [w1, w2, w3, w4] = [1.0, 2.0, 3.0, 4.0].map(weight);
    let near = w1 + w2;
    let far = w3 + w4;
    let total = 1.0 + 2.0 * (near + far);
    // Sample adjacent texels in pairs using linear filtering for two Gaussian weights per tap
    let offset = |first, second: f32, pair: f32| {
        if pair > 0.0 {
            first + second / pair
        } else {
            first
        }
    };
    (
        1.0 / total,
        [
            offset(1.0, w2, near),
            offset(3.0, w4, far),
            near / total,
            far / total,
        ],
    )
}

impl Primitive for FocusPrimitive {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        storage: &mut Storage,
        _: &Rectangle,
        viewport: &Viewport,
    ) {
        let Some(snapshot) = storage.get::<BackdropSnapshot>().cloned() else {
            return;
        };
        if !storage.has::<FocusPipeline>() {
            storage.store(FocusPipeline::new(device, format));
        }
        let pipe = storage
            .get::<FocusPipeline>()
            .expect("startup focus pipeline");
        let scale = viewport.scale_factor() as f32;
        let mut instances = [Region::zeroed(); REGION_LIMIT];
        for (&(bounds, amount), region) in self.regions.iter().zip(&mut instances) {
            let area = bounds * scale;
            let sigma = (amount * scale * 0.65).max(0.1);
            let (center, pairs) = gaussian_taps(sigma);
            *region = Region {
                area: [area.x, area.y, area.x + area.width, area.y + area.height],
                lens: [
                    snapshot.size.0 as f32,
                    snapshot.size.1 as f32,
                    center,
                    5.0 * scale,
                ],
                gaussian_pairs: pairs,
            };
        }
        queue.write_buffer(
            &pipe.instances,
            0,
            bytemuck::cast_slice(&instances[..self.regions.len()]),
        );
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("startup focus backdrop"),
            layout: &pipe.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&snapshot.view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&pipe.sampler),
                },
            ],
        });
        *self.bind_group.lock().expect("startup focus backdrop") = Some(bind_group);
    }

    fn render(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        storage: &Storage,
        target: &wgpu::TextureView,
        _: &Rectangle<u32>,
    ) {
        let Some(pipe) = storage.get::<FocusPipeline>() else {
            return;
        };
        let Some(bind_group) = self
            .bind_group
            .lock()
            .expect("startup focus backdrop")
            .take()
        else {
            return;
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("startup focus"),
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
        pass.set_pipeline(&pipe.pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.set_vertex_buffer(0, pipe.instances.slice(..));
        pass.draw(0..6, 0..self.regions.len() as u32);
    }
}
