use iced::advanced::widget::{self, Id, Operation, operation};
use iced::widget::{Space, button, column, container, image, row, rule, scrollable, text};
use iced::{Alignment, Border, Color, Element, Length, Padding, Rectangle, Task, Vector};
use std::{collections::HashMap, sync::{LazyLock, Mutex}, time::{Duration, Instant}};

use super::dialog::After;
use super::appearance::mix;
use super::icons::{IconKind, IconMotion, button_icon, icon_canvas, moving_icon};
use super::theme::{TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY, outlined_button};
use super::{Message, TITLE_SIDE_INSET, LanoriApp, release};

struct Project {
    name: &'static str,
    _purpose: &'static str,
    version: &'static str,
    license: &'static str,
    version_in_notice: bool,
    fallback: IconKind,
    url: &'static str,
}

const PROJECTS: &[Project] = &[
    Project {
        name: "Terracotta",
        _purpose: "二次开发基础",
        version: "v0.4.2 衍生",
        license: "AGPL-3.0-or-later",
        version_in_notice: false,
        fallback: IconKind::Link,
        url: "https://github.com/burningtnt/Terracotta",
    },
    Project {
        name: "EasyTier",
        _purpose: "联机内核",
        version: env!("TERRACOTTA_ET_VERSION"),
        license: "LGPL-3.0",
        version_in_notice: true,
        fallback: IconKind::Signal,
        url: "https://github.com/EasyTier/EasyTier",
    },
    Project {
        name: "Iced",
        _purpose: "原生界面",
        version: "0.13.1",
        license: "MIT",
        version_in_notice: true,
        fallback: IconKind::Maximize,
        url: "https://github.com/iced-rs/iced",
    },
    Project {
        name: "wgpu",
        _purpose: "GPU 渲染",
        version: "0.19.4",
        license: "MIT / Apache-2.0",
        version_in_notice: true,
        fallback: IconKind::Bolt,
        url: "https://github.com/gfx-rs/wgpu",
    },
    Project {
        name: "Tiny-Skia",
        _purpose: "软件渲染",
        version: "0.11.4",
        license: "BSD-3-Clause",
        version_in_notice: true,
        fallback: IconKind::Palette,
        url: "https://github.com/RazrFalcon/tiny-skia",
    },
    Project {
        name: "reqwest",
        _purpose: "HTTP 客户端",
        version: "0.12.28",
        license: "MIT / Apache-2.0",
        version_in_notice: true,
        fallback: IconKind::External,
        url: "https://github.com/seanmonstar/reqwest",
    },
    Project {
        name: "SQLite",
        _purpose: "本地配置与数据库",
        version: "3.49.1",
        license: "公有领域",
        version_in_notice: true,
        fallback: IconKind::Database,
        url: "https://sqlite.org/",
    },
    Project {
        name: "Lanori Sans",
        _purpose: "字体资源",
        version: "2.04",
        license: "SIL OFL 1.1",
        version_in_notice: false,
        fallback: IconKind::Typography,
        url: "https://github.com/notofonts/noto-cjk",
    },
];

static ART: LazyLock<Vec<(&'static str, image::Handle)>> = LazyLock::new(|| {
    let files: &[(&str, &[u8], bool)] = include!(concat!(env!("OUT_DIR"), "/about_art.rs"));
    files
        .iter()
        .filter(|&&(name, _, _)| name != "github-mark")
        .filter_map(|&(name, bytes, vector)| {
            let handle = if vector {
                raster_artwork(bytes, None)?
            } else {
                image::Handle::from_bytes(bytes)
            };
            Some((name, handle))
        })
        .collect()
});

// Iced 0.13 applies the DPI transform twice to SVG coordinates in Tiny-Skia.
fn raster_artwork(bytes: &[u8], tint: Option<Color>) -> Option<image::Handle> {
    let tree = resvg::usvg::Tree::from_data(bytes, &resvg::usvg::Options::default()).ok()?;
    let size = tree.size();
    let scale = 96.0 / size.width().max(size.height());
    let mut pixels = resvg::tiny_skia::Pixmap::new(
        (size.width() * scale).ceil() as u32, (size.height() * scale).ceil() as u32,
    )?;
    let transform = resvg::tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, transform, &mut pixels.as_mut());
    let tint = tint.map(Color::into_rgba8);
    let rgba = pixels.pixels().iter().flat_map(|pixel| {
        let color = pixel.demultiply();
        let [r, g, b, _] = tint.unwrap_or([color.red(), color.green(), color.blue(), color.alpha()]);
        [r, g, b, color.alpha()]
    }).collect::<Vec<_>>();
    Some(image::Handle::from_rgba(pixels.width(), pixels.height(), rgba))
}

static GITHUB_SVG: LazyLock<Option<&'static [u8]>> = LazyLock::new(|| {
    let files: &[(&str, &[u8], bool)] = include!(concat!(env!("OUT_DIR"), "/about_art.rs"));
    files.iter().find(|&&(name, _, vector)| name == "github-mark" && vector).map(|&(_, bytes, _)| bytes)
});

static GITHUB_CACHE: LazyLock<Mutex<HashMap<(u8, u8, u8), image::Handle>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn github_artwork(accent: Color, size: f32) -> Element<'static, Message> {
    let tint = mix(TEXT_PRIMARY, accent, 0.32);
    let key = (
        (tint.r.clamp(0.0, 1.0) * 255.0).round() as u8,
        (tint.g.clamp(0.0, 1.0) * 255.0).round() as u8,
        (tint.b.clamp(0.0, 1.0) * 255.0).round() as u8,
    );
    if let Some(bytes) = *GITHUB_SVG {
        let mut cache = GITHUB_CACHE.lock().unwrap();
        if let Some(handle) = cache.get(&key) {
            return image(handle.clone()).width(size).height(size).into();
        }
        if let Some(handle) = raster_artwork(bytes, Some(tint)) {
            if cache.len() >= 64 {
                cache.clear();
            }
            cache.insert(key, handle.clone());
            return image(handle).width(size).height(size).into();
        }
    }
    icon_canvas(IconKind::External, size, tint)
}

fn artwork(name: &str, fallback: IconKind, size: f32, accent: Color) -> Element<'static, Message> {
    ART.iter()
        .find(|(key, _)| *key == name)
        .map(|(_, art)| image(art.clone()).width(size).height(size).into())
        .unwrap_or_else(|| icon_canvas(fallback, size, accent))
}

const ROW_HEIGHT: f32 = 65.0;
const LINK_SIZE: f32 = 29.0;
const LINK_HOVER: Duration = Duration::from_millis(180);
const COLUMN_GAP: f32 = 34.0;
pub(super) const PROJECT_SCROLL: &str = "about-projects";

fn project_row(project: &Project, accent: Color, animate: bool, last: bool) -> Element<'_, Message> {
    let identity = column![
        text(project.name).size(16).color(TEXT_PRIMARY),
        text(project.version).size(12).color(TEXT_SECONDARY),
    ].spacing(2).width(Length::Fill);
    let license = text(project.license).size(12).color(TEXT_SECONDARY)
        .width(111).align_x(Alignment::End).wrapping(text::Wrapping::WordOrGlyph);
    let link = button(container(button_icon(IconKind::External, 15.0)).center(Length::Fill))
        .width(LINK_SIZE).height(LINK_SIZE).padding(0)
        .keyboard_label(project.name)
        .style(move |_, status| outline_style(accent, status, 7.0, true))
        .animate_outline(animate.then_some(LINK_HOVER))
        .on_press_with(move || Message::OpenExternalUrl(project.url.into()));
    let row = row![
        artwork(project.name, project.fallback, 24.0, accent),
        identity,
        license,
        link,
    ].spacing(11).align_y(Alignment::Center).width(Length::Fill);
    let line: Element<'_, Message> = if last {
        Space::with_height(1).into()
    } else {
        divider(accent).into()
    };
    column![
        container(row).center_y(ROW_HEIGHT - 1.0).width(Length::Fill),
        line,
    ].width(Length::FillPortion(1)).height(ROW_HEIGHT).into()
}

fn divider(accent: Color) -> rule::Rule<'static, iced::Theme> {
    rule::Rule::horizontal(1).style(move |_| rule::Style {
        color: Color { a: 0.19, ..accent },
        width: 1,
        radius: 0.0.into(),
        fill_mode: rule::FillMode::Full,
    })
}

fn project_columns(width: f32) -> usize {
    if width >= 642.0 { 2 } else { 1 }
}

impl LanoriApp {
    pub(super) fn view_startup_notice(&self) -> Element<'_, Message> {
        let mut projects = column![].spacing(8).width(Length::Fill);
        for pair in PROJECTS.chunks(2) {
            let mut line = row![].spacing(12);
            for project in pair {
                let notice = if project.version_in_notice {
                    text(format!("{} · {}", project.version, project.license))
                } else {
                    text(project.license)
                };
                line = line.push(
                    column![
                        text(project.name).size(13).align_x(Alignment::Center),
                        notice.size(11).color(TEXT_MUTED).align_x(Alignment::Center),
                    ]
                    .spacing(2)
                    .width(Length::FillPortion(1))
                    .align_x(Alignment::Center),
                );
            }
            projects = projects.push(line);
        }
        column![
            icon_canvas(IconKind::Logo, 44.0, self.visual().accent),
            text("Lanori").size(24),
            text("Apu-Hart").size(13).color(TEXT_MUTED),
            text("基于 Terracotta 二次开发，使用 EasyTier 定制内核").size(14).align_x(Alignment::Center),
            text("感谢开源项目的开发者、贡献者和公共节点维护者").size(13).align_x(Alignment::Center),
            super::scroll::vertical(
                projects,
                Length::Fixed((self.window_height - 340.0).clamp(55.0, 164.0)),
                self.motion_enabled(),
            ),
            text("本软件为第三方联机工具，并非 Minecraft 官方产品\n皮肤数据来自 LittleSkin 及 Minecraft 正版皮肤服务")
                .size(12)
                .color(TEXT_SECONDARY)
                .align_x(Alignment::Center),
            button("开始使用")
                .padding([8, 20])
                .style(outlined_button)
                .on_press(Message::DialogChoice(After::AcknowledgeStartupNotice)),
        ]
        .spacing(9)
        .width(Length::Fill)
        .align_x(Alignment::Center)
        .into()
    }

    fn about_width(&self) -> f32 {
        (self.window_width * 0.77).clamp(592.0, 980.0)
            .min((self.window_width - 2.0 * TITLE_SIDE_INSET - 32.0).max(1.0))
    }

    pub(super) fn view_about(&self) -> Element<'_, Message> {
        let accent = self.visual().accent;
        let animate = self.motion_enabled();
        let width = self.about_width();
        let columns = project_columns(width);
        let top = (self.page_height() * 0.078).clamp(12.0, 50.0);
        let split_header = width >= 650.0;
        let author = self.about_author();
        let software = self.about_software();
        let header: Element<'_, Message> = if split_header {
            let separator = container(Space::new(1, 46)).style(move |_| container::Style {
                background: Some(Color { a: 0.20, ..accent }.into()),
                ..Default::default()
            });
            row![software, separator, author].spacing(24).height(58)
                .align_y(Alignment::Center).into()
        } else {
            column![software, author].spacing(10).into()
        };
        let header_height = if split_header { 58.0 } else { 114.0 };
        let available = (self.page_height() - top - header_height - 69.0).max(1.0);
        let row_count = PROJECTS.len().div_ceil(columns);
        let list_height = ROW_HEIGHT * row_count as f32;

        let mut rows = column![].width(Length::Fill);
        for (index, chunk) in PROJECTS.chunks(columns).enumerate() {
            let mut line = row![].spacing(COLUMN_GAP).width(Length::Fill);
            for project in chunk {
                line = line.push(project_row(project, accent, animate, index + 1 == row_count));
            }
            rows = rows.push(line);
        }
        let projects: Element<'_, Message> = if list_height > available {
            let full_rows = (available / ROW_HEIGHT).floor();
            let viewport = if full_rows >= 1.0 { full_rows * ROW_HEIGHT } else { available };
            super::scroll::vertical(rows, Length::Fixed(viewport), animate)
                .id(scrollable::Id::new(PROJECT_SCROLL)).width(Length::Fill).into()
        } else {
            rows.into()
        };
        let body = column![
            header,
            Space::with_height(21),
            divider(accent),
            Space::with_height(13),
            text("第三方项目与资源").size(20).color(TEXT_PRIMARY),
            Space::with_height(7),
            projects,
        ].width(width);
        container(body).width(Length::Fill).height(Length::Fill)
            .padding(Padding { top, ..Padding::ZERO })
            .align_x(Alignment::Center).into()
    }

    pub(super) fn about_link_focused(&self, id: Id) -> Task<Message> {
        let Some(index) = PROJECTS.iter().position(|project| Id::new(project.name) == id) else {
            return Task::none();
        };
        widget::operate(RevealProject {
            top: (index / project_columns(self.about_width())) as f32 * ROW_HEIGHT,
        }).discard()
    }

    fn about_software(&self) -> Element<'_, Message> {
        let accent = self.visual().accent;
        let hover = self.motion_enabled().then_some(LINK_HOVER);
        let checking = self.release.checking();
        let label = if checking { "检查中…" } else { "检查更新" };
        let refresh = if checking {
            let angle = if self.motion_enabled() { self.release.refresh_angle(Instant::now()) } else { 0.0 };
            moving_icon(IconKind::Refresh, 15.0, accent, IconMotion { angle, ..Default::default() })
        } else {
            button_icon(IconKind::Refresh, 15.0)
        };
        let update = button(container(row![
            refresh,
            text(label).size(13),
        ].spacing(6).align_y(Alignment::Center)).center(Length::Fill))
            .width(100).height(34).padding(0)
            .keyboard_label(label)
            .style(move |_, status| outline_style(accent, status, 9.0, false))
            .animate_outline(hover)
            .on_press_maybe((!checking).then_some(Message::Release(release::Event::Manual)));
        let github = button(container(
            github_artwork(accent, 16.0),
        ).center(Length::Fill))
            .width(34).height(34).padding(0)
            .keyboard_label("Lanori GitHub 仓库")
            .style(move |_, status| outline_style(accent, status, 9.0, false))
            .animate_outline(hover)
            .on_press(Message::OpenExternalUrl("https://github.com/Apu-Hart/Lanori".into()));

        row![
            icon_canvas(IconKind::Logo, 58.0, accent),
            column![
                text("Lanori").size(25).color(TEXT_PRIMARY),
                text(env!("TERRACOTTA_VERSION")).size(13).color(TEXT_SECONDARY),
            ].spacing(2),
            row![update, github].spacing(10),
        ].spacing(14).align_y(Alignment::Center).into()
    }

    fn about_author(&self) -> Element<'_, Message> {
        let accent = self.visual().accent;
        let author = button(container(row![
            text("作者主页").size(13),
            Space::with_width(Length::Fill),
            button_icon(IconKind::External, 13.0),
        ].spacing(8).align_y(Alignment::Center)).center_y(Length::Fill))
            .width(109).height(34).padding([0, 12])
            .keyboard_label("Apu-Hart 作者主页")
            .style(move |_, status| outline_style(accent, status, 9.0, false))
            .animate_outline(self.motion_enabled().then_some(LINK_HOVER))
            .on_press(Message::OpenExternalUrl("https://github.com/Apu-Hart".into()));
        row![
            artwork("Apu-Hart", IconKind::About, 46.0, accent),
            text("Apu-Hart").size(18).color(TEXT_PRIMARY),
            Space::with_width(Length::Fill),
            author,
        ].width(Length::Fill).height(46).spacing(11).align_y(Alignment::Center).into()
    }
}

fn outline_style(accent: Color, status: button::Status, radius: f32, project: bool) -> button::Style {
    let (edge, light) = match status {
        button::Status::Hovered => (0.88, 1.0),
        button::Status::Pressed => (0.58, 0.85),
        _ => (0.30, 0.0),
    };
    let base = if project { mix(TEXT_SECONDARY, accent, 0.46) } else { TEXT_PRIMARY };
    button::Style {
        border: Border {
            color: Color { a: edge, ..accent },
            width: 1.0,
            radius: radius.into(),
        },
        text_color: mix(base, TEXT_PRIMARY, light),
        ..Default::default()
    }
}

struct RevealProject {
    top: f32,
}

impl Operation for RevealProject {
    fn container(
        &mut self, _: Option<&Id>, _: Rectangle, visit: &mut dyn FnMut(&mut dyn Operation),
    ) {
        visit(self);
    }

    fn scrollable(
        &mut self, state: &mut dyn operation::Scrollable, id: Option<&Id>,
        bounds: Rectangle, content: Rectangle, translation: Vector,
    ) {
        if id != Some(&Id::new(PROJECT_SCROLL)) {
            return;
        }
        let bottom = self.top + ROW_HEIGHT;
        let y = if self.top < translation.y {
            self.top
        } else if bottom > translation.y + bounds.height {
            (bottom - bounds.height).min(self.top)
        } else {
            return;
        };
        state.scroll_to(scrollable::AbsoluteOffset {
            x: translation.x,
            y: y.clamp(0.0, (content.height - bounds.height).max(0.0)),
        });
    }
}
