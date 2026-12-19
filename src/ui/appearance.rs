use iced::{Color, Theme, theme::Palette};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreset {
    #[default]
    #[serde(alias = "ice")]
    Midnight,
    #[serde(alias = "rose")]
    Mulberry,
    #[serde(alias = "champagne")]
    Moss,
}

#[derive(Clone, Copy, Debug)]
pub struct Visual {
    pub night: Color,
    pub sky: Color,
    pub ribbon: Color,
    pub haze: Color,
    pub glass: Color,
    pub rim: Color,
    pub accent: Color,
    pub glow: Color,
}

impl ThemePreset {
    pub fn visual(self) -> Visual {
        let (night, sky, ribbon, haze, glass, rim, accent, glow) = match self {
            Self::Midnight => (
                [12, 17, 33],
                [24, 36, 67],
                [21, 57, 97],
                [50, 31, 84],
                [30, 43, 73],
                [170, 199, 247],
                [147, 190, 250],
                [104, 165, 247],
            ),
            Self::Mulberry => (
                [27, 15, 26],
                [52, 25, 51],
                [80, 26, 58],
                [53, 28, 79],
                [54, 34, 58],
                [235, 172, 205],
                [234, 166, 198],
                [238, 124, 174],
            ),
            Self::Moss => (
                [13, 25, 23],
                [26, 51, 44],
                [24, 76, 60],
                [70, 54, 34],
                [33, 59, 49],
                [173, 214, 190],
                [158, 219, 184],
                [115, 214, 167],
            ),
        };
        let rgb = |[r, g, b]: [u8; 3]| Color::from_rgb8(r, g, b);
        Visual {
            night: rgb(night),
            sky: rgb(sky),
            ribbon: rgb(ribbon),
            haze: rgb(haze),
            glass: rgb(glass),
            rim: rgb(rim),
            accent: rgb(accent),
            glow: rgb(glow),
        }
    }
}

pub fn mix(from: Color, to: Color, t: f32) -> Color {
    let channel = |a, b| a + (b - a) * t;
    Color::from_rgba(
        channel(from.r, to.r),
        channel(from.g, to.g),
        channel(from.b, to.b),
        channel(from.a, to.a),
    )
}

impl Visual {
    pub fn blend(self, to: Self, t: f32) -> Self {
        Self {
            night: mix(self.night, to.night, t),
            sky: mix(self.sky, to.sky, t),
            ribbon: mix(self.ribbon, to.ribbon, t),
            haze: mix(self.haze, to.haze, t),
            glass: mix(self.glass, to.glass, t),
            rim: mix(self.rim, to.rim, t),
            accent: mix(self.accent, to.accent, t),
            glow: mix(self.glow, to.glow, t),
        }
    }

    pub fn iced_theme(self) -> Theme {
        Theme::custom(
            "Lanori".into(),
            Palette {
                background: self.glass,
                text: crate::ui::theme::TEXT_PRIMARY,
                primary: self.accent,
                success: crate::ui::theme::SUCCESS,
                danger: crate::ui::theme::DANGER,
            },
        )
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    #[serde(alias = "glow")]
    pub theme: ThemePreset,
    pub disable_motion: bool,
    pub hide_ribbons: bool,
}
