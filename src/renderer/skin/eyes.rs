use image::{Rgba, RgbaImage};

#[derive(Clone, Copy, Debug)]
pub(super) struct Eyes {
    left: u8,
    right: u8,
    top: u8,
    height: u8,
}

impl Eyes {
    pub(super) fn detect(pixels: &RgbaImage) -> Option<Self> {
        let scale = pixels.width() / 64;
        let face: [[Option<Rgba<u8>>; 8]; 8] = std::array::from_fn(|y| {
            std::array::from_fn(|x| {
                let left = (8 + x as u32) * scale;
                let top = (8 + y as u32) * scale;
                let sample = *pixels.get_pixel(left, top);
                // Require solid base pixels and clear hat pixels around the eyes, including adjacent edges
                (sample[3] == 255
                    && (top..top + scale).all(|v| {
                        (left..left + scale).all(|u| {
                            *pixels.get_pixel(u, v) == sample
                                && pixels.get_pixel(u + 32 * scale, v)[3] == 0
                        })
                    }))
                .then_some(sample)
            })
        });

        let mut result = None;
        for y in 2..=5 {
            for height in 1..=2 {
                for left in 1..=2 {
                    for right in 4..=5 {
                        let Some(lid) = eye_at(&face, left, y, height) else {
                            continue;
                        };
                        let Some(other_lid) = eye_at(&face, right, y, height) else {
                            continue;
                        };
                        if !similar(lid, other_lid) {
                            continue;
                        }
                        if result.is_some() {
                            return None;
                        }
                        result = Some(Self {
                            left: (8 + left) as u8,
                            right: (8 + right) as u8,
                            top: (8 + y) as u8,
                            height: height as u8,
                        });
                    }
                }
            }
        }
        result
    }

    pub(super) fn atlas(self) -> [f32; 4] {
        [self.left, self.right, self.top, self.height].map(f32::from)
    }
}

fn eye_at(
    face: &[[Option<Rgba<u8>>; 8]; 8],
    x: usize,
    y: usize,
    height: usize,
) -> Option<Rgba<u8>> {
    let skin = face[y + height][x]?;
    let a = face[y][x]?;
    let b = face[y][x + 1]?;
    let (white, iris) = if is_white(a) { (a, b) } else { (b, a) };
    // Match a 2-pixel sclera/iris pair surrounded by similar skin tones
    // Check each iris independently so heterochromia works too (・ω・)
    if is_white(skin)
        || !is_white(white)
        || is_white(iris)
        || ![0, 1, 2]
            .into_iter()
            .any(|i| skin[i].abs_diff(iris[i]) >= 48)
        || ![0, 1, 2]
            .into_iter()
            .any(|i| skin[i].abs_diff(white[i]) >= 28)
        || !(y..y + height).all(|row| face[row][x] == Some(a) && face[row][x + 1] == Some(b))
        || !(y..=y + height).all(|row| {
            [x - 1, x + 2]
                .into_iter()
                .all(|col| face[row][col].is_some_and(|pixel| similar(pixel, skin)))
        })
        || !face[y + height][x + 1].is_some_and(|pixel| similar(pixel, skin))
    {
        return None;
    }
    Some(skin)
}

fn is_white(pixel: Rgba<u8>) -> bool {
    let [r, g, b, _] = pixel.0;
    let min = r.min(g).min(b);
    min >= 216 && r.max(g).max(b) - min <= 24
}

fn similar(a: Rgba<u8>, b: Rgba<u8>) -> bool {
    (0..3).all(|i| a[i].abs_diff(b[i]) <= 32)
}
