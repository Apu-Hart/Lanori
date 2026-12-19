use iced::widget::{image, stack};
use iced::{Color, Element, Vector};
use std::time::{Duration, Instant};

pub(super) const DURATION: Duration = Duration::from_millis(740);

pub(crate) fn system_image(
    theme: super::appearance::ThemePreset, size: u32,
) -> Option<::image::RgbaImage> {
    let ico = include_bytes!("../../build/windows/icon.ico");
    let entry = ico.get(6..6 + usize::from(u16::from_le_bytes([ico[4], ico[5]])) * 16)?
        .chunks_exact(16)
        .min_by_key(|entry| if entry[0] == 0 { 256_u32.abs_diff(size) } else { u32::from(entry[0]).abs_diff(size) })?;
    let len = u32::from_le_bytes(entry[8..12].try_into().ok()?) as usize;
    let start = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
    let mut pixels = ::image::load_from_memory_with_format(ico.get(start..start + len)?, ::image::ImageFormat::Png)
        .ok()?.into_rgba8();
    if theme != super::appearance::ThemePreset::Midnight {
        let accent = theme.visual().accent;
        let target = [accent.r, accent.g, accent.b];
        let min = target.into_iter().fold(1.0_f32, f32::min);
        let max = target.into_iter().fold(0.0_f32, f32::max);
        let hue = target.map(|channel| (channel - min) / (max - min).max(f32::EPSILON));
        for px in pixels.pixels_mut().filter(|px| px[3] != 0) {
            let peak = f32::from(*px.0[..3].iter().max()?);
            let floor = f32::from(*px.0[..3].iter().min()?);
            for (channel, target) in px.0[..3].iter_mut().zip(hue) {
                *channel = (floor + (peak - floor) * target).round() as u8;
            }
        }
    }
    Some(pixels)
}

#[cfg(test)]
#[test]
fn system_icons_keep_the_same_alpha_at_each_shell_size() {
    use super::appearance::ThemePreset::*;
    for size in [16, 20, 24, 32, 48, 64, 256] {
        let blue = system_image(Midnight, size).unwrap();
        let rose = system_image(Mulberry, size).unwrap();
        let green = system_image(Moss, size).unwrap();
        assert_eq!(blue.dimensions(), (size, size));
        for (image, dominant) in [(&blue, 2), (&rose, 0), (&green, 1)] {
            let mut totals = [0u64; 3];
            for pixel in image.pixels() {
                for (total, channel) in totals.iter_mut().zip(pixel.0) {
                    *total += u64::from(channel) * u64::from(pixel[3]);
                }
            }
            assert_eq!(totals.iter().position(|n| n == totals.iter().max().unwrap()), Some(dominant));
        }
        assert!(blue.pixels().zip(rose.pixels()).zip(green.pixels())
            .all(|((a, b), c)| a[3] == b[3] && b[3] == c[3]));
    }
}

pub(super) fn separation(started: Instant, now: Instant, from: f32) -> f32 {
    let t = super::motion::progress(started, now, DURATION);
    if t < 0.40 {
        from + (4.0 - from) * super::motion::smoothstep(t / 0.40)
    } else {
        4.0 * (1.0 - super::motion::smoothstep((t - 0.40) / 0.60))
    }
}

pub(super) fn view(distance: f32, accent: Color) -> Element<'static, super::Message> {
    if distance.abs() <= 0.01 {
        return super::icons::icon_canvas(super::icons::IconKind::Logo, 32.0, accent);
    }
    use super::icons::{IconKind, icon_handle};
    let image = |part| image(icon_handle(IconKind::LogoPart(part), accent)).width(32).height(32).into();
    stack![
        image(1),
        super::dialog::slide_by(image(2), Vector::new(distance, -distance)),
        super::dialog::slide_by(image(4), Vector::new(-distance, distance)),
    ].width(32).height(32).into()
}

pub(super) fn pixels(size: u32, parts: u8, accent: Color) -> Vec<u8> {
    let mut pixels = vec![0; (size * size * 4) as usize];
    let edge = 24.0 / size as f32 * 0.95;
    let coverage = |distance: f32| (0.5 - distance / edge).clamp(0.0, 1.0);
    let primary = [accent.r, accent.g, accent.b];
    let outer = primary.map(|channel| channel * 0.76);
    for (i, pixel) in pixels.chunks_exact_mut(4).enumerate() {
        let x = (i as u32 % size) as f32 + 0.5;
        let y = (i as u32 / size) as f32 + 0.5;
        let x = x * 24.0 / size as f32;
        let y = y * 24.0 / size as f32;
        let mut rgba = [0.0; 4];
        let mut blend = |color: [f32; 3], alpha: f32| {
            let combined = alpha + rgba[3] * (1.0 - alpha);
            if combined > 0.001 {
                for channel in 0..3 {
                    rgba[channel] = (color[channel] * alpha
                        + rgba[channel] * rgba[3] * (1.0 - alpha)) / combined;
                }
                rgba[3] = combined;
            }
        };
        let rx = (x - 12.0).abs() - 5.4;
        let ry = (y - 12.0).abs() - 5.4;
        let distance = rx.max(0.0).hypot(ry.max(0.0)) + rx.max(ry).min(0.0) - 5.2;
        if parts & 1 != 0 {
            blend(primary, 0.14 * coverage(distance));
            blend(primary, 0.45 * coverage(distance.abs() - 0.55));
        }
        let ring = |cx: f32, cy: f32| {
            let dx = x - cx;
            let dy = y - cy;
            let u = (dx - dy) * std::f32::consts::FRAC_1_SQRT_2;
            let v = (dx + dy) * std::f32::consts::FRAC_1_SQRT_2;
            let radius = (u.abs() - 2.6).max(0.0).hypot(v);
            (radius - 2.7).abs() - 1.15
        };
        if parts & 2 != 0 {
            blend(outer, coverage(ring(14.3, 9.7)));
        }
        if parts & 4 != 0 {
            blend(primary, coverage(ring(9.7, 14.3)));
        }
        for (value, channel) in rgba.into_iter().zip(pixel) {
            *channel = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
    pixels
}
