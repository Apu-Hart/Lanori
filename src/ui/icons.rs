use iced::advanced::{Layout, Widget, image::Renderer as _, layout, renderer, widget::Tree};
use iced::widget::image as iced_image;
use iced::{Color, ContentFit, Element, Length, Rectangle, Size, Theme, mouse};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

const ICON_GRID_SIZE: f32 = 24.0;
const ICON_CENTER: f32 = ICON_GRID_SIZE / 2.0;
const WINDOW_OUTLINE_HALF: f32 = 7.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconKind {
    Link,
    LinkHalf(bool),
    Database,
    Typography,
    Settings,
    Bell,
    About,
    Copy,
    Dice(u8),
    Download,
    CloudDownload,
    External,
    Folder,
    Refresh,
    Logo,
    LogoPart(u8),
    Home,
    Skin,
    ChevronUp,
    ChevronDown,
    Back,
    Forward,
    Check,
    Compass,
    Bolt,
    Palette,
    Signal,
    Group,
    Crown,
    Remove,
    More,
    Create,
    Join,
    Minimize,
    Maximize,
    Restore,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    kind: IconKind,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

lazy_static::lazy_static! {
    static ref ICON_CACHE: Mutex<IconCache> = Mutex::new(IconCache::default());
}

#[derive(Default)]
struct IconCache {
    handles: HashMap<CacheKey, iced_image::Handle>,
    order: VecDeque<CacheKey>,
}

/// Rasterize anti-aliased SDF icons into cached RGBA `iced::widget::image::Handle`s
/// Bitmap handles avoid `tiny-skia` SVG/Canvas drift and stay centered at 100%–200% DPI
pub fn icon_canvas<'a, Message: 'a>(
    kind: IconKind,
    size: f32,
    color: Color,
) -> Element<'a, Message> {
    iced_image(icon_handle(kind, color))
        .width(Length::Fixed(size))
        .height(Length::Fixed(size))
        .content_fit(ContentFit::Contain)
        .into()
}

#[derive(Clone, Copy)]
pub(super) struct IconMotion {
    pub angle: f32,
    pub scale: f32,
    pub y: f32,
    pub opacity: f32,
}

impl Default for IconMotion {
    fn default() -> Self {
        Self { angle: 0.0, scale: 1.0, y: 0.0, opacity: 1.0 }
    }
}

pub(super) fn moving_icon<'a, Message: 'a>(
    kind: IconKind, size: f32, color: Color, motion: IconMotion,
) -> Element<'a, Message> {
    Element::new(ButtonIcon { kind, size: Length::Fixed(size), color: Some(color), motion })
}

pub(super) fn button_icon<'a, Message: 'a>(kind: IconKind, size: f32) -> Element<'a, Message> {
    moving_button_icon(kind, size, IconMotion::default())
}

pub(super) fn moving_button_icon<'a, Message: 'a>(
    kind: IconKind, size: f32, motion: IconMotion,
) -> Element<'a, Message> {
    Element::new(ButtonIcon { kind, size: Length::Fixed(size), color: None, motion })
}

struct ButtonIcon {
    kind: IconKind,
    size: Length,
    color: Option<Color>,
    motion: IconMotion,
}

impl<Message> Widget<Message, Theme, iced::Renderer> for ButtonIcon {
    fn size(&self) -> Size<Length> {
        Size::new(self.size, self.size)
    }

    fn layout(&self, _: &mut Tree, _: &iced::Renderer, limits: &layout::Limits) -> layout::Node {
        layout::atomic(limits, self.size, self.size)
    }

    fn draw(
        &self,
        _: &Tree,
        renderer: &mut iced::Renderer,
        _: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        _: mouse::Cursor,
        _: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let scaled = bounds.size() * self.motion.scale;
        let color = self.color.unwrap_or(style.text_color);
        renderer.draw_image(
            iced::advanced::image::Image::new(icon_handle(self.kind, Color { a: 1.0, ..color }))
                .rotation(iced::Radians(self.motion.angle)).opacity(self.motion.opacity * color.a),
            Rectangle {
                x: bounds.x + (bounds.width - scaled.width) * 0.5,
                y: bounds.y + (bounds.height - scaled.height) * 0.5 + self.motion.y,
                width: scaled.width,
                height: scaled.height,
            },
        );
    }
}

const ICON_CACHE_CAPACITY: usize = 512;

pub(crate) fn icon_handle(kind: IconKind, color: Color) -> iced_image::Handle {
    let key = CacheKey {
        kind,
        r: (color.r.clamp(0.0, 1.0) * 255.0).round() as u8,
        g: (color.g.clamp(0.0, 1.0) * 255.0).round() as u8,
        b: (color.b.clamp(0.0, 1.0) * 255.0).round() as u8,
        a: (color.a.clamp(0.0, 1.0) * 255.0).round() as u8,
    };

    let mut cache = ICON_CACHE.lock().unwrap();
    if let Some(handle) = cache.handles.get(&key).cloned() {
        // Move hits to the back so resting theme icons stay resident across color transitions
        if let Some(pos) = cache.order.iter().position(|entry| *entry == key) {
            cache.order.remove(pos);
            cache.order.push_back(key);
        }
        return handle;
    }
    if cache.order.len() >= ICON_CACHE_CAPACITY && let Some(oldest) = cache.order.pop_front() {
        cache.handles.remove(&oldest);
    }
    let handle = rasterize_icon(kind, color);
    cache.handles.insert(key, handle.clone());
    cache.order.push_back(key);
    handle
}

fn dist_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-6 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
}

fn dist_circle_ring(px: f32, py: f32, cx: f32, cy: f32, r: f32) -> f32 {
    (((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - r).abs()
}

fn dist_circle_fill(px: f32, py: f32, cx: f32, cy: f32, r: f32) -> f32 {
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - r
}

fn dist_rounded_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

fn dist_capsule_ring(
    px: f32,
    py: f32,
    cx: f32,
    cy: f32,
    half_len: f32,
    radius: f32,
    angle: f32,
) -> f32 {
    let (s, c) = angle.sin_cos();
    let dx = px - cx;
    let dy = py - cy;
    let rx = dx * c + dy * s;
    let ry = -dx * s + dy * c;
    let d_seg = dist_segment(rx, ry, -half_len, 0.0, half_len, 0.0);
    (d_seg - radius).abs()
}

fn dist_arc(px: f32, py: f32, cx: f32, cy: f32, r: f32, a0: f32, a1: f32) -> f32 {
    let dx = px - cx;
    let dy = py - cy;
    let mut ang = dy.atan2(dx);
    let two_pi = std::f32::consts::TAU;
    while ang < a0 {
        ang += two_pi;
    }
    if ang <= a1 {
        ((dx * dx + dy * dy).sqrt() - r).abs()
    } else {
        let p0x = cx + r * a0.cos();
        let p0y = cy + r * a0.sin();
        let p1x = cx + r * a1.cos();
        let p1y = cy + r * a1.sin();
        let d0 = ((px - p0x).powi(2) + (py - p0y).powi(2)).sqrt();
        let d1 = ((px - p1x).powi(2) + (py - p1y).powi(2)).sqrt();
        d0.min(d1)
    }
}

fn blend_pixel(dst: &mut [u8], r: f32, g: f32, b: f32, a: f32) {
    if a <= 0.001 {
        return;
    }
    let da = dst[3] as f32 / 255.0;
    let out_a = a + da * (1.0 - a);
    if out_a <= 0.001 {
        return;
    }
    let dr = dst[0] as f32 / 255.0;
    let dg = dst[1] as f32 / 255.0;
    let db = dst[2] as f32 / 255.0;
    let out_r = (r * a + dr * da * (1.0 - a)) / out_a;
    let out_g = (g * a + dg * da * (1.0 - a)) / out_a;
    let out_b = (b * a + db * da * (1.0 - a)) / out_a;
    dst[0] = (out_r.clamp(0.0, 1.0) * 255.0).round() as u8;
    dst[1] = (out_g.clamp(0.0, 1.0) * 255.0).round() as u8;
    dst[2] = (out_b.clamp(0.0, 1.0) * 255.0).round() as u8;
    dst[3] = (out_a.clamp(0.0, 1.0) * 255.0).round() as u8;
}

fn rasterize_icon(kind: IconKind, color: Color) -> iced_image::Handle {
    if let IconKind::Logo | IconKind::LogoPart(_) = kind {
        let parts = if let IconKind::LogoPart(parts) = kind { parts } else { 7 };
        return iced_image::Handle::from_rgba(128, 128, super::logo::pixels(128, parts, color));
    }
    let dim = 72;
    let mut pixels = vec![0u8; (dim * dim * 4) as usize];
    let aa = ICON_GRID_SIZE / dim as f32 * 0.95;

    for py in 0..dim {
        for px in 0..dim {
            // Map pixel centers into the standard 24x24 icon coordinate space
            let x = (px as f32 + 0.5) / dim as f32 * ICON_GRID_SIZE;
            let y = (py as f32 + 0.5) / dim as f32 * ICON_GRID_SIZE;
            let idx = ((py * dim + px) * 4) as usize;

            let half_stroke = 0.96;
            let d = match kind {
                IconKind::Link => {
                    let d1 =
                        dist_capsule_ring(x, y, 14.8, 9.2, 2.8, 2.9, -std::f32::consts::FRAC_PI_4);
                    let d2 =
                        dist_capsule_ring(x, y, 9.2, 14.8, 2.8, 2.9, -std::f32::consts::FRAC_PI_4);
                    d1.min(d2) - half_stroke
                }
                IconKind::LinkHalf(upper) => {
                    let direction = if upper { 1.0 } else { -1.0 };
                    dist_capsule_ring(
                        x, y, 12.0 + 2.8 * direction, 12.0 - 2.8 * direction, 2.8, 2.9,
                        -std::f32::consts::FRAC_PI_4,
                    ) - half_stroke
                }
                IconKind::Database => {
                    let ellipse = |center: f32| {
                        ((((x - 12.0) / 7.0).powi(2) + ((y - center) / 2.8).powi(2))
                            .sqrt() - 1.0).abs() * 3.8
                    };
                    let edge = dist_segment(x, y, 5.0, 6.0, 5.0, 17.5)
                        .min(dist_segment(x, y, 19.0, 6.0, 19.0, 17.5));
                    let tiers = if y >= 11.5 {
                        ellipse(11.5).min(if y >= 17.5 { ellipse(17.5) } else { f32::INFINITY })
                    } else {
                        f32::INFINITY
                    };
                    ellipse(6.0).min(tiers).min(edge) - 0.74
                }
                IconKind::Typography => {
                    dist_segment(x, y, 5.0, 7.0, 19.0, 7.0)
                        .min(dist_segment(x, y, 12.0, 7.0, 12.0, 18.0))
                        .min(dist_segment(x, y, 9.0, 18.0, 15.0, 18.0))
                        .min(dist_segment(x, y, 5.0, 7.0, 5.0, 9.0))
                        .min(dist_segment(x, y, 19.0, 7.0, 19.0, 9.0)) - half_stroke
                }
                IconKind::Signal => {
                    let mut distance = f32::INFINITY;
                    for i in 0..4 {
                        let height = 5.0 + 3.4 * i as f32;
                        let cx = 4.5 + 5.0 * i as f32;
                        distance = distance.min(dist_rounded_box(
                            x,
                            y,
                            cx,
                            20.0 - height * 0.5,
                            1.3,
                            height * 0.5,
                            0.65,
                        ));
                    }
                    distance
                }
                IconKind::Compass => {
                    let bezel = dist_circle_ring(x, y, 12.0, 12.0, 8.1);
                    let needle = dist_segment(x, y, 8.7, 15.3, 11.0, 11.0)
                        .min(dist_segment(x, y, 11.0, 11.0, 15.8, 8.2))
                        .min(dist_segment(x, y, 15.8, 8.2, 13.2, 13.3))
                        .min(dist_segment(x, y, 13.2, 13.3, 8.7, 15.3));
                    bezel.min(needle) - 0.84
                }
                IconKind::Bolt => {
                    let vertices = [
                        (13.7, 3.5),
                        (6.4, 13.0),
                        (11.4, 13.0),
                        (10.3, 20.5),
                        (17.8, 10.7),
                        (12.7, 10.7),
                    ];
                    vertices
                        .iter()
                        .zip(vertices.iter().cycle().skip(1))
                        .map(|(&(ax, ay), &(bx, by))| dist_segment(x, y, ax, ay, bx, by))
                        .fold(f32::INFINITY, f32::min)
                        - 0.9
                }
                IconKind::Palette => {
                    let body = dist_arc(x, y, 12.0, 12.0, 8.0, 0.35, 5.75);
                    let inward = dist_arc(x, y, 18.7, 11.2, 2.5, 1.1, 4.7);
                    let mut d = body.min(inward) - 0.9;
                    for (cx, cy) in [(8.0, 9.5), (11.7, 7.2), (7.9, 14.0), (11.8, 16.4)] {
                        d = d.min(dist_circle_fill(x, y, cx, cy, 0.95));
                    }
                    d
                }
                IconKind::Check => {
                    dist_segment(x, y, 5.8, 12.1, 10.0, 16.2)
                        .min(dist_segment(x, y, 10.0, 16.2, 18.2, 7.6))
                        - half_stroke
                }
                IconKind::Forward => {
                    dist_segment(x, y, 5.0, 12.0, 18.8, 12.0)
                        .min(dist_segment(x, y, 13.4, 6.6, 18.8, 12.0))
                        .min(dist_segment(x, y, 18.8, 12.0, 13.4, 17.4))
                        - half_stroke
                }
                IconKind::Folder => {
                    let outline = dist_rounded_box(x, y, 12.0, 13.0, 8.5, 5.5, 1.7).abs();
                    let tab = dist_segment(x, y, 5.0, 5.4, 10.0, 5.4)
                        .min(dist_segment(x, y, 10.0, 5.4, 12.0, 7.5))
                        .min(dist_segment(x, y, 5.0, 5.4, 5.0, 7.5));
                    outline.min(tab) - 0.85
                }
                IconKind::Settings => {
                    let inner = dist_circle_ring(x, y, 12.0, 12.0, 3.0);
                    let mid = dist_circle_ring(x, y, 12.0, 12.0, 6.4);
                    let mut teeth = 1e6f32;
                    for i in 0..8 {
                        let ang = (i as f32) * std::f32::consts::FRAC_PI_4;
                        let (s, c) = ang.sin_cos();
                        let td = dist_segment(
                            x,
                            y,
                            12.0 + c * 6.8,
                            12.0 + s * 6.8,
                            12.0 + c * 9.3,
                            12.0 + s * 9.3,
                        );
                        teeth = teeth.min(td);
                    }
                    inner.min(mid).min(teeth - 0.15) - half_stroke
                }
                IconKind::Bell => {
                    let cap = dist_arc(x, y, 12.0, 10.0, 5.3, std::f32::consts::PI, std::f32::consts::TAU);
                    let left = dist_segment(x, y, 6.7, 10.0, 6.7, 14.3)
                        .min(dist_segment(x, y, 6.7, 14.3, 4.7, 17.2));
                    let right = dist_segment(x, y, 17.3, 10.0, 17.3, 14.3)
                        .min(dist_segment(x, y, 17.3, 14.3, 19.3, 17.2));
                    let base = dist_segment(x, y, 4.7, 17.2, 19.3, 17.2);
                    let clapper = dist_arc(x, y, 12.0, 18.5, 2.4, 0.35, std::f32::consts::PI - 0.35);
                    cap.min(left).min(right).min(base).min(clapper) - half_stroke
                }
                IconKind::ChevronUp | IconKind::ChevronDown => {
                    let rise = if kind == IconKind::ChevronUp {
                        -4.0
                    } else {
                        4.0
                    };
                    let edge = ICON_CENTER - rise;
                    let tip = ICON_CENTER + rise;
                    dist_segment(x, y, ICON_CENTER - 7.0, edge, ICON_CENTER, tip).min(dist_segment(
                        x,
                        y,
                        ICON_CENTER,
                        tip,
                        ICON_CENTER + 7.0,
                        edge,
                    )) - half_stroke
                }
                IconKind::Group => {
                    dist_circle_fill(x, y, 8.0, 7.5, 2.7)
                        .min(dist_circle_fill(x, y, 16.5, 8.3, 2.3))
                        .min(dist_rounded_box(x, y, 8.0, 16.0, 4.5, 2.6, 1.8))
                        .min(dist_rounded_box(x, y, 16.5, 16.0, 3.7, 2.3, 1.6))
                }
                IconKind::Crown => {
                    dist_segment(x, y, 4.0, 7.5, 6.5, 17.0)
                        .min(dist_segment(x, y, 6.5, 17.0, 17.5, 17.0))
                        .min(dist_segment(x, y, 17.5, 17.0, 20.0, 7.5))
                        .min(dist_segment(x, y, 20.0, 7.5, 15.5, 11.0))
                        .min(dist_segment(x, y, 15.5, 11.0, 12.0, 5.5))
                        .min(dist_segment(x, y, 12.0, 5.5, 8.5, 11.0))
                        .min(dist_segment(x, y, 8.5, 11.0, 4.0, 7.5))
                        - half_stroke
                }
                IconKind::More => (x - 6.0).hypot(y - 12.0)
                    .min((x - 12.0).hypot(y - 12.0)).min((x - 18.0).hypot(y - 12.0)) - 1.6,
                IconKind::Remove => dist_segment(x, y, 6.0, 12.0, 18.0, 12.0) - half_stroke,
                IconKind::CloudDownload => {
                    let cloud = dist_segment(x, y, 5.5, 15.0, 4.0, 13.0)
                        .min(dist_segment(x, y, 4.0, 13.0, 4.8, 9.8))
                        .min(dist_segment(x, y, 4.8, 9.8, 8.0, 8.9))
                        .min(dist_segment(x, y, 8.0, 8.9, 10.5, 5.5))
                        .min(dist_segment(x, y, 10.5, 5.5, 14.4, 5.6))
                        .min(dist_segment(x, y, 14.4, 5.6, 17.0, 9.3))
                        .min(dist_segment(x, y, 17.0, 9.3, 19.5, 9.8))
                        .min(dist_segment(x, y, 19.5, 9.8, 20.4, 13.0))
                        .min(dist_segment(x, y, 20.4, 13.0, 18.6, 15.0));
                    cloud.min(dist_segment(x, y, 12.0, 11.6, 12.0, 20.0))
                        .min(dist_segment(x, y, 12.0, 20.0, 8.8, 16.8))
                        .min(dist_segment(x, y, 12.0, 20.0, 15.2, 16.8)) - half_stroke
                }
                IconKind::Back => {
                    dist_segment(x, y, 5.0, 12.0, 19.0, 12.0)
                        .min(dist_segment(x, y, 5.0, 12.0, 11.0, 6.0))
                        .min(dist_segment(x, y, 5.0, 12.0, 11.0, 18.0))
                        - half_stroke
                }
                IconKind::Skin => {
                    let frame = dist_rounded_box(x, y, 12.0, 11.5, 8.0, 8.0, 2.5).abs();
                    let eyes = dist_circle_fill(x, y, 8.5, 10.5, 1.1)
                        .min(dist_circle_fill(x, y, 15.5, 10.5, 1.1));
                    (frame - half_stroke).min(eyes)
                }
                IconKind::Home => {
                    let roof = dist_segment(x, y, 3.0, 11.0, 12.0, 3.5)
                        .min(dist_segment(x, y, 12.0, 3.5, 21.0, 11.0));
                    let walls = dist_segment(x, y, 5.5, 9.5, 5.5, 20.0)
                        .min(dist_segment(x, y, 18.5, 9.5, 18.5, 20.0))
                        .min(dist_segment(x, y, 5.5, 20.0, 18.5, 20.0));
                    roof.min(walls) - half_stroke
                }
                IconKind::Create => {
                    let frame = dist_circle_ring(x, y, 12.0, 12.0, 8.8);
                    let plus = dist_segment(x, y, 8.0, 12.0, 16.0, 12.0)
                        .min(dist_segment(x, y, 12.0, 8.0, 12.0, 16.0));
                    frame.min(plus) - half_stroke
                }
                IconKind::Join => {
                    let door = dist_segment(x, y, 11.5, 3.8, 20.0, 3.8)
                        .min(dist_segment(x, y, 20.0, 3.8, 20.0, 20.2))
                        .min(dist_segment(x, y, 20.0, 20.2, 11.5, 20.2));
                    let arrow = dist_segment(x, y, 3.2, 12.0, 15.2, 12.0)
                        .min(dist_segment(x, y, 10.6, 7.3, 15.2, 12.0))
                        .min(dist_segment(x, y, 10.6, 16.7, 15.2, 12.0));
                    door.min(arrow) - half_stroke
                }
                IconKind::Minimize => {
                    dist_segment(
                        x,
                        y,
                        ICON_CENTER - WINDOW_OUTLINE_HALF,
                        ICON_CENTER,
                        ICON_CENTER + WINDOW_OUTLINE_HALF,
                        ICON_CENTER,
                    ) - half_stroke
                }
                IconKind::Maximize => {
                    dist_rounded_box(
                        x,
                        y,
                        ICON_CENTER,
                        ICON_CENTER,
                        WINDOW_OUTLINE_HALF,
                        WINDOW_OUTLINE_HALF,
                        1.3,
                    )
                    .abs()
                        - half_stroke
                }
                IconKind::Restore => {
                    let offset = 1.5;
                    let front_half = WINDOW_OUTLINE_HALF - offset;
                    let front = dist_rounded_box(
                        x,
                        y,
                        ICON_CENTER - offset,
                        ICON_CENTER + offset,
                        front_half,
                        front_half,
                        1.1,
                    )
                    .abs();
                    let min = ICON_CENTER - WINDOW_OUTLINE_HALF;
                    let max = ICON_CENTER + WINDOW_OUTLINE_HALF;
                    let back_half = WINDOW_OUTLINE_HALF / 2.0;
                    let back = dist_segment(x, y, ICON_CENTER - back_half, min, max, min)
                        .min(dist_segment(x, y, max, min, max, ICON_CENTER + back_half));
                    front.min(back) - half_stroke
                }
                IconKind::Close => {
                    let min = ICON_CENTER - 6.0;
                    let max = ICON_CENTER + 6.0;
                    dist_segment(x, y, min, min, max, max)
                        .min(dist_segment(x, y, max, min, min, max))
                        - half_stroke
                }
                IconKind::About => {
                    let ring = dist_circle_ring(x, y, 12.0, 12.0, 8.6) - half_stroke;
                    let stem = dist_segment(x, y, 12.0, 11.2, 12.0, 16.0) - half_stroke;
                    let dot = dist_circle_fill(x, y, 12.0, 7.8, 1.15);
                    ring.min(stem).min(dot)
                }
                IconKind::Dice(face) => {
                    let body = dist_rounded_box(x, y, 12.0, 12.0, 8.0, 8.0, 2.9).abs() - 0.9;
                    let dot = |dx, dy| dist_circle_fill(x, y, dx, dy, 1.12);
                    let mut d = body;
                    let number = face.min(5) + 1;
                    if number % 2 != 0 { d = d.min(dot(12.0, 12.0)); }
                    if number >= 2 { d = d.min(dot(8.5, 8.5)).min(dot(15.5, 15.5)); }
                    if number >= 4 { d = d.min(dot(15.5, 8.5)).min(dot(8.5, 15.5)); }
                    if number == 6 { d = d.min(dot(8.5, 12.0)).min(dot(15.5, 12.0)); }
                    d
                }
                IconKind::Download => {
                    (dist_segment(x, y, 12.0, 4.0, 12.0, 15.0) - 1.0)
                        .min(dist_segment(x, y, 8.5, 11.5, 12.0, 15.0) - 1.0)
                        .min(dist_segment(x, y, 12.0, 15.0, 15.5, 11.5) - 1.0)
                        .min(dist_segment(x, y, 5.0, 19.0, 19.0, 19.0) - 1.0)
                }
                IconKind::External => {
                    (dist_segment(x, y, 11.0, 13.0, 19.0, 5.0) - 1.0)
                        .min(dist_segment(x, y, 13.0, 5.0, 19.0, 5.0) - 1.0)
                        .min(dist_segment(x, y, 19.0, 5.0, 19.0, 11.0) - 1.0)
                        .min(dist_segment(x, y, 5.0, 8.0, 5.0, 19.0) - 1.0)
                        .min(dist_segment(x, y, 5.0, 19.0, 16.0, 19.0) - 1.0)
                        .min(dist_segment(x, y, 16.0, 19.0, 16.0, 15.0) - 1.0)
                        .min(dist_segment(x, y, 5.0, 8.0, 9.0, 8.0) - 1.0)
                }
                IconKind::Copy => {
                    let front = dist_rounded_box(x, y, 14.6, 14.6, 5.4, 5.4, 1.8).abs();
                    let back_top = dist_segment(x, y, 5.0, 4.0, 14.2, 4.0);
                    let back_left = dist_segment(x, y, 4.0, 5.0, 4.0, 14.2);
                    let back_corner = dist_arc(
                        x,
                        y,
                        5.6,
                        5.6,
                        1.6,
                        std::f32::consts::PI,
                        std::f32::consts::PI * 1.5,
                    );
                    front.min(back_top).min(back_left).min(back_corner) - half_stroke
                }
                IconKind::Refresh => {
                    let arc = dist_arc(x, y, 12.0, 12.0, 7.4, 0.15, std::f32::consts::TAU - 0.85);
                    let a1 = dist_segment(x, y, 18.8, 4.4, 18.8, 9.2);
                    let a2 = dist_segment(x, y, 14.0, 9.2, 18.8, 9.2);
                    arc.min(a1).min(a2) - half_stroke
                }
                IconKind::Logo | IconKind::LogoPart(_) => 1e6,
            };

            let cov = (0.5 - d / aa).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(
                    &mut pixels[idx..idx + 4],
                    color.r,
                    color.g,
                    color.b,
                    color.a * cov,
                );
            }
        }
    }

    iced_image::Handle::from_rgba(dim, dim, pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::appearance::ThemePreset;

    fn dominant_channel(pixels: &[u8]) -> usize {
        let mut totals = [0u64; 3];
        for px in pixels.chunks_exact(4) {
            let alpha = u64::from(px[3]);
            totals[0] += u64::from(px[0]) * alpha;
            totals[1] += u64::from(px[1]) * alpha;
            totals[2] += u64::from(px[2]) * alpha;
        }
        totals
            .iter()
            .enumerate()
            .max_by_key(|(_, total)| *total)
            .map(|(idx, _)| idx)
            .unwrap()
    }

    #[test]
    fn theme_logo_and_ui_icons_produce_distinct_theme_colors() {
        let midnight = ThemePreset::Midnight.visual().accent;
        let mulberry = ThemePreset::Mulberry.visual().accent;
        let moss = ThemePreset::Moss.visual().accent;

        // Logo pixels must carry each theme's dominant color channel (Blue / Red / Green)
        assert_eq!(dominant_channel(&crate::ui::logo::pixels(64, 7, midnight)), 2);
        assert_eq!(dominant_channel(&crate::ui::logo::pixels(64, 7, mulberry)), 0);
        assert_eq!(dominant_channel(&crate::ui::logo::pixels(64, 7, moss)), 1);

        // Icon cache must distinguish icons across themes and return distinct RGBA handles
        for kind in [IconKind::Logo, IconKind::Home, IconKind::Settings, IconKind::About] {
            let h_mid = icon_handle(kind, midnight);
            let h_mul = icon_handle(kind, mulberry);
            let h_mos = icon_handle(kind, moss);
            assert_ne!(h_mid, h_mul);
            assert_ne!(h_mul, h_mos);
            assert_ne!(h_mid, h_mos);
            assert_eq!(h_mid, icon_handle(kind, midnight));
        }
    }

    #[test]
    fn icon_cache_lru_keeps_resting_icons_under_rapid_theme_transitions() {
        let midnight = ThemePreset::Midnight.visual().accent;
        let mulberry = ThemePreset::Mulberry.visual().accent;
        let moss = ThemePreset::Moss.visual().accent;

        let initial_logo = icon_handle(IconKind::Logo, moss);
        for step in 0..45 {
            let t = (step % 15) as f32 / 14.0;
            let c = crate::ui::appearance::mix(midnight, mulberry, t);
            let _ = icon_handle(IconKind::Settings, c);
            let _ = icon_handle(IconKind::Home, c);
            let _ = icon_handle(IconKind::About, c);
            let _ = icon_handle(IconKind::Logo, c);
            // Touch moss resting icon midway so LRU preserves it
            if step % 10 == 0 {
                assert_eq!(icon_handle(IconKind::Logo, moss), initial_logo);
            }
        }
        assert_eq!(icon_handle(IconKind::Logo, moss), initial_logo);
    }
}
