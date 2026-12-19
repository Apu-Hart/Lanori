mod eyes;

use std::cell::Cell;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use bytemuck::{Pod, Zeroable};
use glam::{Quat, Vec3};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, renderer, widget::Tree};
use iced::widget::image;
use iced::{Element, Event, Length, Point, Rectangle, Size, Theme, mouse, window};
use iced_wgpu::graphics::Viewport;
use iced_wgpu::primitive::{Primitive, Renderer as _, Storage};
use iced_wgpu::wgpu;
use rand_core::{OsRng, TryRngCore};

use self::eyes::Eyes;

use crate::skins::{Model, Skin};

const FRAME: Duration = Duration::from_millis(16);
const BLINK_CLOSE: f32 = 0.075;
const BLINK_HOLD: f32 = 0.05;
const BLINK_OPEN: f32 = 0.10;
const BLINK_LENGTH: f32 = BLINK_CLOSE + BLINK_HOLD + BLINK_OPEN;

#[derive(Debug, Default)]
pub(crate) struct SkinTexture {
    gpu: Mutex<Option<UploadedSkin>>,
    detail: OnceLock<Detail>,
    pose: Mutex<Pose>,
}

impl SkinTexture {
    pub(crate) fn pause(&self) {
        self.pose.lock().expect("skin pose lock").pause();
    }
}

struct Preview {
    pixels: Arc<::image::RgbaImage>,
    texture: Arc<SkinTexture>,
    model: Model,
    animate: bool,
    opacity: f32,
    height: f32,
}

#[derive(Debug)]
struct Detail {
    parts: [Part; 6],
    eyes: Option<Eyes>,
}

#[derive(Debug)]
struct Pose {
    rotation: Quat,
    zoom: f32,
    zoom_target: f32,
    pressed: Option<Point>,
    auto_spin: f32,
    gait: f32,
    blink: Option<f32>,
    last: Option<Instant>,
    first_frame: Cell<bool>,
}

impl Default for Pose {
    fn default() -> Self {
        Self {
            rotation: Quat::from_rotation_x(-0.17) * Quat::from_rotation_y(0.65),
            zoom: 0.87,
            zoom_target: 0.87,
            pressed: None,
            auto_spin: 0.62,
            gait: 0.0,
            blink: None,
            last: None,
            first_frame: Cell::new(true),
        }
    }
}

impl Pose {
    fn pause(&mut self) {
        self.last = None;
        self.pressed = None;
        self.zoom = self.zoom_target;
    }

    fn advance(&mut self, seconds: f32, blinking: bool) {
        self.gait = (self.gait + seconds * 5.1).rem_euclid(std::f32::consts::TAU);
        if self.pressed.is_none() {
            self.auto_spin = (self.auto_spin + seconds * 2.0).min(0.62);
            self.rotation =
                (self.rotation * Quat::from_rotation_y(seconds * self.auto_spin)).normalize();
        }
        if blinking {
            let blink = self.blink.get_or_insert_with(|| -blink_interval());
            *blink += seconds;
            if *blink >= BLINK_LENGTH {
                *blink -= BLINK_LENGTH + blink_interval();
            }
        }
    }

    fn eyelid(&self) -> f32 {
        let Some(t) = self.blink else { return 0.0 };
        let closed = (t / BLINK_CLOSE)
            .min((BLINK_LENGTH - t) / BLINK_OPEN)
            .clamp(0.0, 1.0);
        closed * closed * (3.0 - 2.0 * closed)
    }
}

fn blink_interval() -> f32 {
    3.0 + (OsRng.try_next_u32().unwrap_or(u32::MAX / 2) as f32 / u32::MAX as f32) * 4.0
}

pub fn view<'a, Message: 'a>(
    skin: &Skin,
    animate: bool,
    height: f32,
    opacity: f32,
) -> Element<'a, Message> {
    Element::new(Preview {
        pixels: skin.pixels.clone(),
        texture: Arc::clone(&skin.texture),
        model: skin.model,
        animate,
        opacity,
        height,
    })
}

pub fn thumbnail(skin: &Skin) -> image::Handle {
    let size = Size::new(128.0, 128.0);
    let parts = build_model(
        skin.model,
        skin.pixels.height() == skin.pixels.width(),
        false,
    );
    let faces = project(
        &parts,
        Quat::from_rotation_x(-0.13) * Quat::from_rotation_y(0.32),
        0.0,
        size,
        (size.height / 38.0).min(size.width / 28.0),
        None,
    );
    image::Handle::from_rgba(128, 128, raster(&faces, &skin.pixels, size, false))
}

impl<Message> Widget<Message, Theme, iced::Renderer> for Preview {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fixed(self.height))
    }

    fn layout(&self, _: &mut Tree, _: &iced::Renderer, limits: &layout::Limits) -> layout::Node {
        layout::atomic(limits, Length::Fill, Length::Fixed(self.height))
    }

    fn on_event(
        &mut self,
        _: &mut Tree,
        event: Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _: &iced::Renderer,
        _: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) -> iced::event::Status {
        let mut pose = self.texture.pose.lock().expect("skin pose lock");
        let redraw =
            |shell: &mut Shell<'_, Message>| shell.request_redraw(window::RedrawRequest::NextFrame);
        let visible = layout.bounds().intersection(viewport).is_some();
        match event {
            Event::Window(window::Event::RedrawRequested(now)) => {
                if !visible {
                    pose.pause();
                    return iced::event::Status::Ignored;
                }
                let elapsed = pose
                    .last
                    .replace(now)
                    .map_or(Duration::ZERO, |last| now.saturating_duration_since(last));
                let seconds = if elapsed > Duration::from_millis(140) {
                    0.0
                } else {
                    elapsed.as_secs_f32().min(0.05)
                };
                if self.animate {
                    let blinking = self
                        .texture
                        .detail
                        .get()
                        .is_some_and(|detail| detail.eyes.is_some());
                    pose.advance(seconds, blinking);
                }
                let zoom_delta = pose.zoom_target - pose.zoom;
                if zoom_delta.abs() > 0.001 {
                    pose.zoom += zoom_delta * (1.0 - (-seconds * 20.0).exp());
                } else {
                    pose.zoom = pose.zoom_target;
                }
                if self.animate || pose.zoom != pose.zoom_target {
                    shell.request_redraw(window::RedrawRequest::At(now + FRAME));
                } else {
                    pose.last = None;
                }
            }
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if visible && let Some(position) = cursor.position_over(layout.bounds()) {
                    pose.pressed = Some(position);
                    pose.auto_spin = 0.0;
                    return iced::event::Status::Captured;
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { position }) => {
                if let Some(previous) = pose.pressed {
                    pose.pressed = Some(position);
                    let axis = Vec3::new(
                        (previous.y - position.y) * 0.011,
                        (position.x - previous.x) * 0.015,
                        0.0,
                    );
                    // Rotate around the view-plane axis perpendicular to the drag
                    pose.rotation = (Quat::from_scaled_axis(axis) * pose.rotation).normalize();
                    redraw(shell);
                    return iced::event::Status::Captured;
                }
            }
            Event::Mouse(
                mouse::Event::ButtonReleased(mouse::Button::Left) | mouse::Event::CursorLeft,
            ) => {
                if pose.pressed.take().is_some() {
                    redraw(shell);
                }
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta })
                if visible && cursor.is_over(layout.bounds()) =>
            {
                let amount = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => y,
                    mouse::ScrollDelta::Pixels { y, .. } => y / 40.0,
                };
                let target = (pose.zoom_target * (amount * 0.095).exp()).clamp(0.55, 1.0);
                pose.zoom_target = target;
                if !self.animate {
                    pose.zoom = target;
                }
                redraw(shell);
                return iced::event::Status::Captured;
            }
            Event::Window(window::Event::Unfocused) => pose.pause(),
            Event::Window(window::Event::Focused) => {
                pose.pause();
                redraw(shell);
            }
            _ => {}
        }
        iced::event::Status::Ignored
    }

    fn mouse_interaction(
        &self,
        _: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _: &Rectangle,
        _: &iced::Renderer,
    ) -> mouse::Interaction {
        if self
            .texture
            .pose
            .lock()
            .expect("skin pose lock")
            .pressed
            .is_some()
        {
            mouse::Interaction::Grabbing
        } else if cursor.is_over(layout.bounds()) {
            mouse::Interaction::Grab
        } else {
            mouse::Interaction::default()
        }
    }

    fn draw(
        &self,
        _: &Tree,
        renderer: &mut iced::Renderer,
        _: &Theme,
        _: &renderer::Style,
        layout: Layout<'_>,
        _: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        if bounds.intersection(viewport).is_none() {
            return;
        }
        let detail = self.texture.detail.get_or_init(|| Detail {
            parts: build_model(
                self.model,
                self.pixels.height() == self.pixels.width(),
                true,
            ),
            eyes: Eyes::detect(&self.pixels),
        });
        let (first_frame, faces) = {
            let pose = self.texture.pose.lock().expect("skin pose lock");
            let faces = project(
                &detail.parts,
                pose.rotation,
                pose.gait,
                bounds.size(),
                bounds.width.min(bounds.height) * pose.zoom / 38.0,
                detail.eyes.map(|eyes| (eyes, pose.eyelid())),
            );
            (pose.first_frame.replace(false), faces)
        };
        match renderer {
            iced::Renderer::Primary(gpu) => {
                let opacity = gpu.draw_opacity();
                gpu.draw_primitive(
                    bounds,
                    Mesh {
                        faces,
                        canvas: bounds.size(),
                        pixels: self.pixels.clone(),
                        texture: Arc::clone(&self.texture),
                        opacity,
                        first_frame,
                    },
                );
            }
            iced::Renderer::Secondary(cpu) => {
                use iced::advanced::image::Renderer;
                let pixels = raster(&faces, &self.pixels, bounds.size(), true);
                let handle = image::Handle::from_rgba(128, 128, pixels);
                cpu.draw_image(
                    iced::advanced::image::Image::new(handle)
                        .filter_method(iced::widget::image::FilterMethod::Linear)
                        .opacity(self.opacity),
                    bounds,
                );
                if first_frame {
                    super::diagnostics::record_event(
                        "skin_first_frame",
                        serde_json::json!({"backend": "software"}),
                    );
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Face {
    points: [[f32; 3]; 4],
    uv: [[f32; 2]; 4],
    depth: f32,
    shade: f32,
    overlay: bool,
    blink: Option<(Eyes, f32)>,
}

#[derive(Debug)]
struct ModelFace {
    points: [Vec3; 4],
    uv: [[f32; 2]; 4],
    normal: Vec3,
    shade: f32,
    overlay: bool,
    double_sided: bool,
}

#[derive(Debug)]
struct Part {
    hinge: Vec3,
    faces: Vec<ModelFace>,
}

struct BoxPart {
    min: [f32; 3],
    size: [f32; 3],
    uv: [f32; 2],
    shell: [f32; 2],
    mirrored: bool,
}

fn build_model(model: Model, modern: bool, detail: bool) -> [Part; 6] {
    let arm = if model == Model::Slim && modern {
        3.0
    } else {
        4.0
    };
    let parts = [
        BoxPart {
            min: [-4., 8., -4.],
            size: [8., 8., 8.],
            uv: [0., 0.],
            shell: [32., 0.],
            mirrored: false,
        },
        BoxPart {
            min: [-4., -4., -2.],
            size: [8., 12., 4.],
            uv: [16., 16.],
            shell: [16., 32.],
            mirrored: false,
        },
        BoxPart {
            min: [-4. - arm, -4., -2.],
            size: [arm, 12., 4.],
            uv: [40., 16.],
            shell: [40., 32.],
            mirrored: false,
        },
        BoxPart {
            min: [4., -4., -2.],
            size: [arm, 12., 4.],
            uv: if modern { [32., 48.] } else { [40., 16.] },
            shell: [48., 48.],
            mirrored: !modern,
        },
        BoxPart {
            min: [-4., -16., -2.],
            size: [4., 12., 4.],
            uv: [0., 16.],
            shell: [0., 32.],
            mirrored: false,
        },
        BoxPart {
            min: [0., -16., -2.],
            size: [4., 12., 4.],
            uv: if modern { [16., 48.] } else { [0., 16.] },
            shell: [0., 48.],
            mirrored: !modern,
        },
    ];
    std::array::from_fn(|index| {
        let part = &parts[index];
        let [w, h, d] = part.size;
        let hinge = Vec3::Y
            * (part.min[1]
                + match index {
                    0 => 0.0,
                    2 | 3 => h - 1.0,
                    _ => h,
                });
        let mut model_faces = Vec::with_capacity(12);
        for overlay in [false, true] {
            if overlay && !modern && index != 0 {
                continue;
            }
            let [u, v] = if overlay { part.shell } else { part.uv };
            let p = if overlay {
                if index == 0 {
                    if detail { 0.5 } else { 0.42 }
                } else if detail {
                    0.25
                } else {
                    0.24
                }
            } else {
                0.0
            };
            let [x, y, z] = part.min;
            let (l, r, b, t, k, f) = (x - p, x + w + p, y - p, y + h + p, z - p, z + d + p);
            let faces = [
                (
                    [[l, t, f], [r, t, f], [r, b, f], [l, b, f]],
                    [u + d, v + d, w, h],
                    [0., 0., 1.],
                    1.0,
                ),
                (
                    [[r, t, k], [l, t, k], [l, b, k], [r, b, k]],
                    [u + d + w + d, v + d, w, h],
                    [0., 0., -1.],
                    0.83,
                ),
                (
                    [[l, t, k], [l, t, f], [l, b, f], [l, b, k]],
                    [u, v + d, d, h],
                    [-1., 0., 0.],
                    0.79,
                ),
                (
                    [[r, t, f], [r, t, k], [r, b, k], [r, b, f]],
                    [u + d + w, v + d, d, h],
                    [1., 0., 0.],
                    0.88,
                ),
                (
                    [[l, t, k], [r, t, k], [r, t, f], [l, t, f]],
                    [u + d, v, w, d],
                    [0., 1., 0.],
                    1.0,
                ),
                (
                    [[l, b, f], [r, b, f], [r, b, k], [l, b, k]],
                    [u + d + w, v, w, d],
                    [0., -1., 0.],
                    0.67,
                ),
            ];
            for (i, (points, rect, normal, shade)) in faces.iter().enumerate() {
                let alternate = if part.mirrored && i == 2 {
                    faces[3].1
                } else if part.mirrored && i == 3 {
                    faces[2].1
                } else {
                    *rect
                };
                let [u, v, w, h] = alternate;
                let (left, right) = if part.mirrored {
                    (u + w, u)
                } else {
                    (u, u + w)
                };
                let height = if modern { 64. } else { 32. };
                let (top, bottom) = if i == 5 && detail {
                    (v + h, v)
                } else {
                    (v, v + h)
                };
                let normal = Vec3::from_array(*normal);
                model_faces.push(ModelFace {
                    points: points.map(Vec3::from_array),
                    uv: [
                        [left / 64., top / height],
                        [right / 64., top / height],
                        [right / 64., bottom / height],
                        [left / 64., bottom / height],
                    ],
                    normal,
                    shade: if detail {
                        // White ambient fill with soft directional light in linear space
                        let key = Vec3::new(0.35, 0.7, 0.62);
                        0.92 + 0.11 * normal.dot(key).max(0.0)
                    } else {
                        *shade
                    },
                    overlay,
                    double_sided: detail && overlay,
                });
            }
        }
        Part {
            hinge,
            faces: model_faces,
        }
    })
}

fn project(
    parts: &[Part; 6],
    rotation: Quat,
    gait: f32,
    canvas: Size,
    factor: f32,
    blink: Option<(Eyes, f32)>,
) -> Vec<Face> {
    let stride = gait.sin();
    let angles = [
        stride * 0.045,
        0.0,
        stride * 0.46,
        -stride * 0.46,
        -stride * 0.56,
        stride * 0.56,
    ];
    let bob = Vec3::Y * ((1.0 - (2.0 * gait).cos()) * 0.24);
    let mut visible = Vec::with_capacity(54);
    for (index, (part, angle)) in parts.iter().zip(angles).enumerate() {
        let joint = Quat::from_rotation_x(angle);
        let part_rotation = rotation * joint;
        let shift = rotation * (part.hinge + bob - joint * part.hinge);
        for face in &part.faces {
            let normal_z = (part_rotation * face.normal).z;
            if if face.double_sided {
                normal_z.abs() <= 0.001
            } else {
                normal_z <= 0.001
            } {
                continue;
            }
            let points = face.points.map(|point| {
                let Vec3 { x, y, z } = part_rotation * point + shift;
                [
                    canvas.width * 0.5 + x * factor,
                    canvas.height * 0.5 - y * factor,
                    z,
                ]
            });
            visible.push(Face {
                points,
                uv: face.uv,
                depth: points.iter().map(|p| p[2]).sum::<f32>() * 0.25,
                shade: face.shade,
                overlay: face.overlay,
                blink: blink.filter(|_| index == 0 && !face.overlay && face.normal == Vec3::Z),
            });
        }
    }
    visible.sort_by(|a, b| a.depth.total_cmp(&b.depth));
    visible
}

fn raster(faces: &[Face], pixels: &::image::RgbaImage, canvas: Size, detail: bool) -> Vec<u8> {
    let scale = pixels.width() as f32 / 64.0;
    let atlas_height = pixels.height() as f32 / scale;
    let mut out = vec![0u8; 128 * 128 * 4];
    let mut depths = detail.then(|| vec![f32::NEG_INFINITY; 128 * 128]);
    let passes: &[bool] = if detail { &[false, true] } else { &[false] };
    for &translucent in passes {
        for face in faces {
            if translucent && !face.overlay {
                continue;
            }
            let [o, a, _, b] = face.points.map(|p| {
                [
                    p[0] * 128. / canvas.width,
                    p[1] * 128. / canvas.height,
                    p[2],
                ]
            });
            let (ax, ay, bx, by) = (a[0] - o[0], a[1] - o[1], b[0] - o[0], b[1] - o[1]);
            let determinant = ax * by - ay * bx;
            if determinant.abs() < 0.01 {
                continue;
            }
            let corner = [o[0] + ax + bx, o[1] + ay + by];
            let range = |axis: usize| {
                let values = [o[axis], a[axis], b[axis], corner[axis]];
                (values
                    .into_iter()
                    .fold(f32::INFINITY, f32::min)
                    .floor()
                    .max(0.) as usize)
                    ..(values
                        .into_iter()
                        .fold(f32::NEG_INFINITY, f32::max)
                        .ceil()
                        .min(128.) as usize)
            };
            for y in range(1) {
                for x in range(0) {
                    let dx = x as f32 + 0.5 - o[0];
                    let dy = y as f32 + 0.5 - o[1];
                    let u = (dx * by - dy * bx) / determinant;
                    let v = (ax * dy - ay * dx) / determinant;
                    if !(0. ..1.).contains(&u) || !(0. ..1.).contains(&v) {
                        continue;
                    }
                    let tex_x = (face.uv[0][0] + (face.uv[1][0] - face.uv[0][0]) * u) * 64.0;
                    let mut tex_y =
                        (face.uv[0][1] + (face.uv[3][1] - face.uv[0][1]) * v) * atlas_height;
                    if let Some((eyes, closed)) = face.blink {
                        let [left, right, top, height] = eyes.atlas();
                        let within_eye = (left..left + 2.0).contains(&tex_x)
                            || (right..right + 2.0).contains(&tex_x);
                        if within_eye && (top..top + height * closed).contains(&tex_y) {
                            tex_y = top + height + 0.5;
                        }
                    }
                    let color = pixels.get_pixel(
                        ((tex_x * scale) as u32).min(pixels.width() - 1),
                        ((tex_y * scale) as u32).min(pixels.height() - 1),
                    );
                    let pixel = y * 128 + x;
                    let dst = &mut out[pixel * 4..][..4];

                    if let Some(depths) = &mut depths {
                        let alpha = if face.overlay { color[3] } else { 255 };
                        if alpha == 0 || translucent == (alpha == 255) {
                            continue;
                        }
                        let z = o[2] + (a[2] - o[2]) * u + (b[2] - o[2]) * v;
                        if z < depths[pixel] {
                            continue;
                        }
                        if !translucent {
                            depths[pixel] = z;
                        }
                        blend_pixel(dst, color.0, alpha, face.shade);
                    } else if !face.overlay || color[3] >= 128 {
                        for c in 0..3 {
                            dst[c] = (color[c] as f32 * face.shade) as u8;
                        }
                        dst[3] = 255;
                    }
                }
            }
        }
    }
    out
}

fn blend_pixel(dst: &mut [u8], color: [u8; 4], alpha: u8, shade: f32) {
    let alpha = f32::from(alpha) / 255.0;
    let behind = f32::from(dst[3]) / 255.0 * (1.0 - alpha);
    let coverage = alpha + behind;
    for c in 0..3 {
        let value = from_srgb(color[c]) * shade * alpha + from_srgb(dst[c]) * behind;
        let value = (value / coverage).clamp(0.0, 1.0);
        let srgb = if value <= 0.003_130_8 {
            value * 12.92
        } else {
            1.055 * value.powf(1.0 / 2.4) - 0.055
        };
        dst[c] = (srgb * 255.0).round() as u8;
    }
    dst[3] = (coverage * 255.0).round() as u8;
}

fn from_srgb(channel: u8) -> f32 {
    let value = f32::from(channel) / 255.0;
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Vertex {
    pos: [f32; 3],
    uv: [f32; 2],
    flags: [f32; 4],
    eyes: [f32; 4],
}

#[derive(Debug)]
struct Mesh {
    faces: Vec<Face>,
    canvas: Size,
    pixels: Arc<::image::RgbaImage>,
    texture: Arc<SkinTexture>,
    opacity: f32,
    first_frame: bool,
}

#[derive(Debug)]
struct UploadedSkin {
    context: Weak<()>,
    atlas: wgpu::BindGroup,
    vertices: wgpu::Buffer,
}

const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth16Unorm;

struct Pipeline {
    depth_only: wgpu::RenderPipeline,
    solid: wgpu::RenderPipeline,
    translucent: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    context: Arc<()>,
    depth: Option<(Size<u32>, wgpu::TextureView)>,
}

impl Pipeline {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("skin mesh"),
            source: wgpu::ShaderSource::Wgsl(include_str!("skin.wgsl").into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("skin atlas"),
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
            label: None,
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let pipeline = |solid, write_mask| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("skin model"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: "vs_main",
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Vertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &wgpu::vertex_attr_array![0=>Float32x3, 1=>Float32x2, 2=>Float32x4, 3=>Float32x4],
                }],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: if solid { "fs_solid" } else { "fs_translucent" },
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: solid,
                depth_compare: wgpu::CompareFunction::LessEqual,
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
        })
        };
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor::default());
        Self {
            depth_only: pipeline(true, wgpu::ColorWrites::empty()),
            solid: pipeline(true, wgpu::ColorWrites::ALL),
            translucent: pipeline(false, wgpu::ColorWrites::ALL),
            layout,
            sampler,
            context: Arc::new(()),
            depth: None,
        }
    }

    fn resize_depth(&mut self, device: &wgpu::Device, size: Size<u32>) {
        if self
            .depth
            .as_ref()
            .is_some_and(|(current, _)| *current == size)
        {
            return;
        }
        // Iced custom primitive pass shares the viewport color attachment
        let depth = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("skin depth"),
            size: wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: DEPTH_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        self.depth = Some((
            size,
            depth.create_view(&wgpu::TextureViewDescriptor::default()),
        ));
    }
}

impl Primitive for Mesh {
    fn requires_backdrop(&self) -> bool {
        false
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
        if !storage.has::<Pipeline>() {
            storage.store(Pipeline::new(device, format));
        }
        let pipe = storage.get_mut::<Pipeline>().unwrap();
        let physical = viewport.physical_size();
        if physical.width == 0 || physical.height == 0 || self.faces.is_empty() {
            return;
        }
        pipe.resize_depth(device, physical);
        let context = Arc::downgrade(&pipe.context);
        let Ok(mut uploaded) = self.texture.gpu.lock() else {
            return;
        };
        if uploaded
            .as_ref()
            .is_none_or(|skin| !skin.context.ptr_eq(&context))
        {
            let started = Instant::now();
            let (width, height) = self.pixels.dimensions();
            let size = wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            };
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("skin png"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            queue.write_texture(
                texture.as_image_copy(),
                self.pixels.as_raw(),
                wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: Some(height),
                },
                size,
            );
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &pipe.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&pipe.sampler),
                    },
                ],
            });
            let vertices = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("skin vertices"),
                size: (6 * 2 * 6 * 6 * std::mem::size_of::<Vertex>()) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            *uploaded = Some(UploadedSkin {
                context,
                atlas: group,
                vertices,
            });
            super::diagnostics::record_event(
                "skin_gpu_upload_enqueued",
                serde_json::json!({"us": started.elapsed().as_micros(), "width": width, "height": height}),
            );
        }
        let Some(uploaded) = uploaded.as_ref() else {
            return;
        };
        let size = viewport.logical_size();
        let sx = bounds.width / self.canvas.width.max(1.0);
        let sy = bounds.height / self.canvas.height.max(1.0);
        let mut vertices = Vec::with_capacity(self.faces.len() * 6);
        for face in &self.faces {
            let (eyes, closed) = face
                .blink
                .map_or(([0.0; 4], 0.0), |(eyes, closed)| (eyes.atlas(), closed));
            for i in [0, 1, 2, 0, 2, 3] {
                let [x, y, z] = face.points[i];
                vertices.push(Vertex {
                    pos: [
                        (x * sx + bounds.x) * 2. / size.width - 1.,
                        1. - (y * sy + bounds.y) * 2. / size.height,
                        0.5 - z / 64.0,
                    ],
                    uv: face.uv[i],
                    flags: [
                        face.shade,
                        if face.overlay { 1. } else { 0. },
                        if format.is_srgb() {
                            self.opacity
                        } else {
                            -self.opacity
                        },
                        closed,
                    ],
                    eyes,
                });
            }
        }
        queue.write_buffer(&uploaded.vertices, 0, bytemuck::cast_slice(&vertices));
    }

    fn render(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        storage: &Storage,
        target: &wgpu::TextureView,
        clip: &Rectangle<u32>,
    ) {
        let Some(pipe) = storage.get::<Pipeline>() else {
            return;
        };
        let Ok(uploaded) = self.texture.gpu.lock() else {
            return;
        };
        let (Some(skin), Some((_, depth))) = (uploaded.as_ref(), pipe.depth.as_ref()) else {
            return;
        };
        if !skin.context.ptr_eq(&Arc::downgrade(&pipe.context))
            || clip.width == 0
            || clip.height == 0
            || self.faces.is_empty()
        {
            return;
        }
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("skin mesh pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: depth,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Discard,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_scissor_rect(clip.x, clip.y, clip.width, clip.height);
        pass.set_bind_group(0, &skin.atlas, &[]);
        pass.set_vertex_buffer(0, skin.vertices.slice(..));
        let vertices = self.faces.len() as u32 * 6;
        // Draw only the nearest opaque surface per pixel during fades so inner faces do not bleed through
        if self.opacity < 1.0 {
            pass.set_pipeline(&pipe.depth_only);
            pass.draw(0..vertices, 0..1);
        }
        pass.set_pipeline(&pipe.solid);
        pass.draw(0..vertices, 0..1);
        pass.set_pipeline(&pipe.translucent);
        pass.draw(0..vertices, 0..1);
        if self.first_frame {
            super::diagnostics::record_event(
                "skin_first_frame",
                serde_json::json!({"backend": "gpu"}),
            );
        }
    }
}
