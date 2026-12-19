use std::io::Cursor;
use std::path::Path;
use crate::room_controller::{Player, Roster};
use std::time::Duration;

use iced::widget::{scrollable, text_input};
use iced::{Task, window};

use super::dialog::After;
use super::dock::NavTab;
use super::skin_browser::SkinMessage;
use super::{Message, LanoriApp, capture_frame};
use crate::skins::{self, Asset, Listing, Model, Skin};

pub(super) const FIXTURE_BASE: u64 = u64::MAX - 1000;
const NAMES: [&str; 6] = [
    "标准 64×64",
    "细手臂 64×64",
    "透明外层",
    "旧版 64×32",
    "高清 128×128",
    "慢速加载",
];

pub(super) fn fixture_listing(index: usize) -> Listing {
    let variant = index % NAMES.len();
    Listing {
        title: format!("{} · {:02}", NAMES[variant], index + 1),
        asset: Asset::LittleSkin(FIXTURE_BASE + index as u64),
        model_hint: Some(if variant == 1 {
            Model::Slim
        } else {
            Model::Classic
        }),
        hd_hint: None,
        texture_hash: None,
        uploader: Some("本地验证样本".into()),
        uploaded: None,
    }
}

pub(super) fn scroll_fixture_enabled() -> bool {
    std::env::var_os("TERRALINK_SKIN_SCROLL_FIXTURE").as_deref() == Some(std::ffi::OsStr::new("1"))
}

pub(super) fn dedup_fixture_enabled() -> bool {
    std::env::var_os("TERRALINK_SKIN_DEDUP_FIXTURE").as_deref() == Some(std::ffi::OsStr::new("1"))
}

pub(super) fn final_skin_fixture() -> bool {
    std::env::var_os("TERRALINK_FINAL_SKIN_FIXTURE").as_deref() == Some(std::ffi::OsStr::new("1"))
}

pub(super) const DEDUP_ORIGINAL: u64 = FIXTURE_BASE + 21;

pub(super) fn scroll_fixture_page(page: u32, query: &str) -> skins::SearchPage {
    let pages = if final_skin_fixture() && !dedup_fixture_enabled() { 16 } else { 12 };
    const PAGE_SIZE: usize = 20;
    let mut items = Vec::new();
    if (1..=pages).contains(&page) {
        let first = (page - 1) as usize * PAGE_SIZE;
        if first > 0 {
            items.push(fixture_listing(first - 1));
        }
        items.extend((first..first + PAGE_SIZE).map(|index| {
            let mut item = fixture_listing(index);
            if dedup_fixture_enabled() {
                match index {
                    0 => item.title = "转载样本 · 重复纹理".into(),
                    21 => item.title = "原创样本 · 重复纹理".into(),
                    22 => item.title = "纤细样本 · 相同像素".into(),
                    23 => item.title = "经典样本 · 外层不同".into(),
                    24 => item.title = "高清样本 · 尺寸不同".into(),
                    _ => {}
                }
                if (21..=24).contains(&index) {
                    item.model_hint = Some(if index == 22 { Model::Slim } else { Model::Classic });
                }
            }
            item
        }));
        if dedup_fixture_enabled() && !query.is_empty() {
            items.retain(|item| item.title.contains(query));
        }
    }
    skins::SearchPage { items, filtered: 0, next: if page < pages {
        skins::Pagination::More(page + 1)
    } else {
        skins::Pagination::End
    } }
}

pub(super) fn fixture_skin(item: Listing) -> Result<Skin, &'static str> {
    let Asset::LittleSkin(id) = item.asset else {
        return Err("样本编号无效");
    };
    if id == FIXTURE_BASE + 119 && (!final_skin_fixture() || dedup_fixture_enabled()) {
        return Err("无效样本材质");
    }
    let index = (id - FIXTURE_BASE) as usize;
    let dedup = dedup_fixture_enabled();
    let key = if dedup && (21..=24).contains(&index) { 0 } else { index };
    let variant = key % NAMES.len();
    let scale = if variant == 4 || dedup && index == 24 { 2 } else { 1 };
    let height = if variant == 3 { 32 } else { 64 };
    let pixels = image::RgbaImage::from_fn(64 * scale, height * scale, |x, y| {
        let (x, y) = (x / scale, y / scale);
        let alpha = if y < 16 && x >= 32 || y >= 32 && (x + y) % 7 < 4 {
            0
        } else if variant == 2 && (y >= 32 || x >= 32) {
            110
        } else {
            255
        };
        let face = (8..16).contains(&x) && (8..16).contains(&y);
        if face && (y == 11 && matches!(x, 10 | 13) || y == 14 && (11..=12).contains(&x)) {
            image::Rgba([37, 30, 48, 255])
        } else if face {
            image::Rgba([238, 176, 139, 255])
        } else {
            let pattern = ((x / 4 + y / 4) % 5) as u8 * 14;
            image::Rgba([
                if dedup { (key as u8).wrapping_add(pattern) } else { 44 + pattern },
                if dedup && index == 23 && x >= 48 && y >= 48 { 1 } else { 87 + (variant as u8 * 19) },
                165 + pattern,
                alpha,
            ])
        }
    });
    let mut png = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(pixels)
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|_| "无法编码本地样本")?;
    let model = item.model_hint;
    skins::from_png(item, model, png.into_inner().into(), None).map_err(crate::skins::ResourceError::message)
}

pub(super) fn scroll_skins(y: f32) -> Task<Message> {
    scrollable::scroll_to(
        scrollable::Id::new("skin-list"),
        scrollable::AbsoluteOffset { x: 0.0, y },
    )
}

pub(super) fn sequence(
    id: window::Id,
    dir: &Path,
    clip: &str,
    frames: u64,
    interval_ms: u64,
) -> Task<Message> {
    Task::batch((0..frames).map(|index| {
        let path = dir.join(format!("clip-{clip}-{index:03}.png"));
        Task::future(tokio::time::sleep(Duration::from_millis(index * interval_ms)))
            .then(move |()| capture_frame(id, path.clone()))
    }))
}

fn room_fixture(state: &str, count: usize) -> super::RoomStatusSnapshot {
    let players = ["联机房主", "样本玩家一", "样本玩家二", "样本玩家三"];
    super::RoomStatusSnapshot {
        state_name: state.into(),
        lifecycle_id: Some("acceptance-only-room".into()),
        room_code: (state == "host-ok").then(|| "A/AAAAAAAA0".into()),
        guest_url: (state == "guest-ok").then(|| "127.0.0.1:25565".into()),
        exception_type: (state == "exception").then_some(1),
        roster: matches!(state, "host-ok" | "guest-ok").then(|| Roster {
            game_ready: None,
            game_lan: None,
            game_revision: None,
            close_notice: true,
            nickname_updates: true,
            member_rtt: true,
            room_name: "第四轮验收房间".into(),
            capacity: 8,
            members: players[..count].iter().enumerate().map(|(index, name)| Player {
                id: format!("fixture-{index}"),
                name: (*name).into(),
            }).collect(),
            pending: Vec::new(),
        }),
        ..Default::default()
    }
}

pub(super) fn navigation_step(
    app: &mut LanoriApp, id: window::Id, dir: &Path, step: usize,
) -> Task<Message> {
    use super::appearance::ThemePreset::{Midnight, Moss, Mulberry};
    use NavTab::{About, Play, Settings, Skins};
    use std::time::Instant;

    let route = [Play, About, Settings, Skins, Play, Settings, About, Skins, Settings, Play, Skins, About, Play];
    let themes = [(Midnight, "midnight"), (Mulberry, "mulberry"), (Moss, "moss")];
    if step == 0 {
        app.config.skin_notice_acknowledged = true;
        app.reduced_motion = true;
        let _ = app.update(Message::ActivateTab(About));
        assert!(app.page_transition.is_none() && app.dock_transition.is_none() && app.dock_icon_motion.is_none());
        let _ = app.update(Message::ActivateTab(Play));
        app.reduced_motion = false;
        return app.skins.capture_fixtures();
    }
    let step = step - 1;
    const PHASES: usize = 7;
    let cycle = (route.len() - 1) * PHASES;
    let Some(&(theme, label)) = themes.get(step / cycle) else {
        let extra = step - cycle * themes.len();
        const GEAR_FRAMES_MS: [u64; 6] = [0, 65, 130, 195, 260, 330];
        match extra {
            0 => return app.update(Message::SelectTab(Settings)),
            1..=12 => {
                let frame = (extra - 1) / 2;
                let script = app.capture_script.as_mut().unwrap();
                if extra % 2 == 0 {
                    return capture_frame(id, dir.join(format!("gear-{:03}ms.png", GEAR_FRAMES_MS[frame])));
                }
                if frame == 0 {
                    script.navigation_frame = Some(Instant::now());
                    let activate = app.update(Message::ActivateTab(Settings));
                    assert!(app.page_transition.is_none() && app.dock_transition.is_none());
                    assert!(app.dock_icon_motion.is_some());
                    return activate;
                }
                let start = app.dock_icon_motion.unwrap().started;
                script.navigation_frame = Some(start + Duration::from_millis(GEAR_FRAMES_MS[frame]));
                return Task::none();
            }
            13 => {
                app.capture_script.as_mut().unwrap().navigation_frame = None;
                return app.update(Message::SelectTab(Play));
            }
            14 => {}
            _ => {
                assert!(app.page_transition.is_none() && app.dock_transition.is_none() && app.dock_icon_motion.is_none());
                #[cfg(windows)]
                if std::env::var_os("TERRALINK_VERIFY_SYSTEM_ICONS").is_some() {
                    verify_system_icons(app);
                }
                return app.exit_program();
            }
        }
        let start = Instant::now();
        let mut tasks = Vec::new();
        for count in 0..100 {
            let now = start + Duration::from_millis(3 * count);
            app.capture_script.as_mut().unwrap().navigation_frame = Some(now);
            let target = NavTab::ALL[(count as usize + 1) % 4];
            let position = app.dock_position(now).unwrap();
            let before = app.page_offsets(now);
            tasks.push(app.update(Message::ActivateTab(target)));
            assert_eq!(app.active_tab, target);
            assert!((position - app.dock_position(now).unwrap()).abs() < 0.0001);
            for (old, new) in before.into_iter().zip(app.page_offsets(now)) {
                assert!(old.abs() >= 1.0 || (old - new).abs() < 0.0001);
            }
        }
        app.capture_script.as_mut().unwrap().navigation_frame = None;
        return Task::batch(tasks);
    };
    let pair = step % cycle / PHASES;
    let (from, to) = (route[pair], route[pair + 1]);
    let phase = step % PHASES;
    if phase == 0 {
        assert_eq!(app.active_tab, from);
        let start = Instant::now();
        app.capture_script.as_mut().unwrap().navigation_frame = Some(start);
        let select = app.update(Message::ActivateTab(to));
        assert_eq!(app.active_tab, to);
        let transition = app.page_transition.unwrap();
        let _ = app.update(Message::ActivateTab(to));
        assert_eq!(app.page_transition, Some(transition));
        return select;
    }
    let capture = |name| capture_frame(id, dir.join(format!("{label}-{from:?}-{to:?}-{name}.png")));
    // Screenshots replay the last draw list. Keep its paragraph owners alive until readback.
    match phase {
        1 => capture("start"),
        2 => {
            let start = app.page_transition.unwrap().0;
            app.capture_script.as_mut().unwrap().navigation_frame = Some(start + Duration::from_millis(105));
            if pair == 0 { app.update(Message::SelectTheme(theme)) } else { Task::none() }
        }
        3 => capture("middle"),
        4 => {
            app.capture_script.as_mut().unwrap().navigation_frame = None;
            Task::none()
        }
        5 | 6 => {
            assert!(app.page_transition.is_none() && app.dock_transition.is_none() && app.dock_icon_motion.is_none());
            assert_eq!(app.dock_position(Instant::now()), super::dock_index(to));
            capture(if phase == 5 { "end" } else { "stable" })
        }
        _ => unreachable!(),
    }
}

pub(super) const ROOM_SETTINGS_STEPS: usize = 16;

pub(super) fn room_settings_step(
    app: &mut LanoriApp, id: window::Id, dir: &Path, step: usize,
) -> Task<Message> {
    use super::appearance::ThemePreset::{Midnight, Moss, Mulberry};
    let Some(&(theme, label)) = [(Midnight, "midnight"), (Mulberry, "mulberry"), (Moss, "moss")].get(step / ROOM_SETTINGS_STEPS) else {
        #[cfg(windows)]
        if std::env::var_os("TERRALINK_VERIFY_SYSTEM_ICONS").is_some() {
            verify_system_icons(app);
        }
        return app.exit_program();
    };
    let capture = |view| capture_frame(id, dir.join(format!("{label}-{view}.png")));
    let room = |state| super::RoomStatusSnapshot {
        room_id: Some("fixture-network".into()), relay_session: Some(8),
        ..room_fixture(state, 3)
    };
    match step % ROOM_SETTINGS_STEPS {
        0 => {
            app.active_tab = NavTab::Play;
            app.room_snap = room("host-ok");
            let theme = app.update(Message::SelectTheme(theme));
            Task::batch([theme, app.update(Message::OpenRoomSettings)])
        }
        1 => {
            assert!(app.room_settings.as_ref().is_some_and(|settings| settings.hosting && settings.capacity == 8));
            capture("host")
        }
        2 => {
            app.room_snap.relay_allow = true;
            Task::none()
        }
        3 => capture("host-relay-on"),
        4 => app.update(Message::DialogChoice(After::Dismiss)),
        5 => {
            app.room_snap = room("guest-ok");
            app.update(Message::OpenRoomSettings)
        }
        6 => {
            assert!(app.room_settings.as_ref().is_some_and(|settings| !settings.hosting));
            capture("guest")
        }
        7 => app.update(Message::SetRelayPreference(true)),
        8 => {
            let ignored = app.update(Message::RelayModalConfirm);
            assert!(app.dialog.as_ref().is_some_and(|dialog| dialog.kind == super::DialogKind::Relay && !dialog.is_closing()));
            assert!(app.relay_saving.is_none());
            Task::batch([ignored, capture("authorization-countdown")])
        }
        9 => app.update(Message::DialogChoice(After::Dismiss)),
        10 => {
            assert!(app.room_settings.as_ref().is_some_and(|settings| !settings.hosting));
            app.update(Message::DialogChoice(After::Dismiss))
        }
        11 => app.update(Message::ToggleLogMenu),
        12 => capture("log-menu"),
        13 => {
            let frames = if crate::renderer::diagnostics::detect_render_backend().is_hardware_gpu() {
                sequence(id, dir, &format!("{label}-about"), 5, 65)
            } else {
                Task::none()
            };
            Task::batch([
                app.update(Message::CloseLogMenu),
                app.update(Message::SelectTab(NavTab::About)),
                frames,
            ])
        }
        14 => capture("about"),
        _ => app.update(Message::SelectTab(NavTab::Play)),
    }
}

#[cfg(windows)]
fn verify_system_icons(app: &mut LanoriApp) {
    use crate::win_native::{current_rss_mb, find_main_hwnd};
    use winapi::um::processthreadsapi::{GetCurrentProcess, GetProcessHandleCount};
    use winapi::um::winuser::{GetDpiForWindow, ICON_BIG, ICON_SMALL, SendMessageW, WM_GETICON};
    use super::appearance::ThemePreset::{Midnight, Moss, Mulberry};

    let hwnd = find_main_hwnd();
    assert!(!hwnd.is_null());
    let window_icons = || unsafe {
        [ICON_SMALL, ICON_BIG].map(|slot| SendMessageW(hwnd, WM_GETICON, slot as usize, 0))
    };
    let resources = || {
        let mut handles = 0;
        assert_ne!(unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut handles) }, 0);
        (handles, current_rss_mb())
    };
    let themes = [Midnight, Mulberry, Moss];
    let icons = themes.map(|theme| {
        let _ = app.update(Message::SelectTheme(theme));
        window_icons()
    });
    for slot in 0..2 {
        assert!(icons.iter().all(|pair| pair[slot] != 0));
        assert_ne!(icons[0][slot], icons[1][slot]);
        assert_ne!(icons[0][slot], icons[2][slot]);
        assert_ne!(icons[1][slot], icons[2][slot]);
    }

    let (handles_before, rss_before) = resources();
    for change in 0..100 {
        let index = change % themes.len();
        let _ = app.update(Message::SelectTheme(themes[index]));
        assert_eq!(window_icons(), icons[index]);
    }
    let (handles_after, rss_after) = resources();
    super::record_event("system_icon_stress", serde_json::json!({
        "changes": 100, "window_dpi": unsafe { GetDpiForWindow(hwnd) },
        "unique_window_icon_pairs": icons.len(),
        "process_handles_before": handles_before, "process_handles_after": handles_after,
        "working_set_mib_before": rss_before, "working_set_mib_after": rss_after,
    }));
}

pub(super) fn join_input_step(
    app: &mut LanoriApp, id: window::Id, dir: &Path, step: usize,
) -> Task<Message> {
    use iced::keyboard::{Event, Key, Location, Modifiers, key::{Code, Named, Physical}};
    use super::appearance::ThemePreset::{Midnight, Moss, Mulberry};

    let Some(&(theme, name)) = [(Midnight, "midnight"), (Mulberry, "mulberry"), (Moss, "moss")].get(step / 31) else {
        return app.exit_program();
    };
    let capture = |state| capture_frame(id, dir.join(format!("{name}-{state}.png")));
    let key = |key: Key, modifiers, text| Message::WindowEvent(id, iced::Event::Keyboard(Event::KeyPressed {
        modified_key: key.clone(),
        key,
        physical_key: Physical::Code(Code::KeyA),
        location: Location::Standard,
        modifiers,
        text,
    }));
    let navigate = |named| key(Key::Named(named), Modifiers::empty(), None);
    match step % 31 {
        0 => Task::batch([
            app.update(Message::SelectTheme(theme)),
            app.update(Message::ClickShowJoin),
        ]),
        1 => {
            assert!(app.join_editor_open());
            assert_eq!(app.join_input.focus, 0);
            assert!(app.join_input.character(0).is_none());
            capture("empty")
        }
        slot @ 2..=10 => {
            let ch = b"k7m2x9a4p"[slot - 2] as char;
            let text = ch.to_string();
            let input = app.update(key(Key::Character(text.clone().into()), Modifiers::empty(), Some(text.into())));
            assert_eq!(app.join_input.character(slot - 2), Some(ch.to_ascii_uppercase()));
            if slot == 2 {
                Task::batch([input, sequence(id, dir, &format!("{name}-first-focus"), 13, 24)])
            } else {
                input
            }
        }
        11 => {
            assert_eq!(app.join_input.code(), "K/7M2X9A4P");
            capture("typed")
        }
        12 => app.update(navigate(Named::Backspace)),
        13 => {
            assert_eq!(app.join_input.focus, 8);
            assert!(app.join_input.character(8).is_none());
            capture("backspace")
        }
        14 => app.update(Message::JoinPaste("k/7m2x9a4p".into())),
        15 => {
            assert_eq!(app.join_input.code(), "K/7M2X9A4P");
            capture("paste")
        }
        16 => {
            let _ = app.update(navigate(Named::ArrowLeft));
            let left = app.update(navigate(Named::ArrowLeft));
            assert_eq!(app.join_input.focus, 7);
            Task::batch([left, sequence(id, dir, &format!("{name}-last-focus"), 13, 24)])
        }
        17 => {
            let right = app.update(navigate(Named::ArrowRight));
            assert_eq!(app.join_input.focus, 8);
            right
        }
        18 => {
            let select = app.update(key(Key::Character("a".into()), Modifiers::CTRL, None));
            assert!(app.join_input.selected);
            select
        }
        19 => capture("selected"),
        20..=23 => {
            #[cfg(windows)]
            {
                use winapi::um::winuser::{WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE};
                match step % 31 {
                    20 => join_cell_mouse(id, WM_MOUSEMOVE, 0),
                    21 => Task::batch([capture("hover"), join_cell_mouse(id, WM_LBUTTONDOWN, 1)]),
                    22 => capture("pressed"),
                    _ => join_cell_mouse(id, WM_LBUTTONUP, 0),
                }
            }
            #[cfg(not(windows))]
            Task::none()
        }
        24 => {
            #[cfg(windows)]
            {
                assert_eq!(app.join_input.focus, 4);
                assert!(!app.join_input.selected);
            }
            capture("mouse")
        }
        25 => app.update(Message::DialogChoice(After::Dismiss)),
        26 => app.update(Message::SelectTab(NavTab::Settings)),
        27 => capture("settings"),
        28 => app.update(Message::SettingsSection(true)),
        29 => capture("settings-notifications"),
        _ => Task::batch([
            app.update(Message::SettingsSection(false)),
            app.update(Message::SelectTab(NavTab::Play)),
        ]),
    }
}

#[cfg(windows)]
fn join_cell_mouse(id: window::Id, message: u32, flags: usize) -> Task<Message> {
    use window::raw_window_handle::RawWindowHandle;
    use winapi::shared::windef::RECT;
    use winapi::um::winuser::{GetClientRect, PostMessageW};

    window::run_with_handle(id, move |handle| {
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return;
        };
        let hwnd = handle.hwnd.get() as _;
        let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        // The centered join panel places its middle cell over the client midpoint.
        unsafe {
            assert_ne!(GetClientRect(hwnd, &mut rect), 0);
            let center = ((rect.right / 2) as u16 as isize) | (((rect.bottom / 2) as u16 as isize) << 16);
            assert_ne!(PostMessageW(hwnd, message, flags, center), 0);
        }
    }).discard()
}

pub(super) fn redesign_step(
    app: &mut LanoriApp, id: window::Id, dir: &Path, step: usize,
) -> Task<Message> {
    match step {
        0 => {
            let mut snapshot = room_fixture("host-ok", 3);
            if let Some(roster) = &mut snapshot.roster {
                roster.room_name = "周末生存世界".into();
                roster.capacity = 10;
                if let Some(identity) = &app.identity {
                    roster.members[0].id.clone_from(&identity.public_key_hex);
                }
            }
            app.handle_message(Message::PollRoomResult(snapshot))
        }
        1 => capture_frame(id, dir.join("01-room.png")),
        2 => app.handle_message(Message::SelectTab(NavTab::About)),
        3 => capture_frame(id, dir.join("02-about.png")),
        4 => scrollable::snap_to(scrollable::Id::new(super::about::PROJECT_SCROLL), scrollable::RelativeOffset::END),
        5 => {
            if app.window_width < 760.0 || app.window_height < 600.0 {
                capture_frame(id, dir.join("02-about-end.png"))
            } else {
                Task::none()
            }
        }
        6 => {
            let mut snapshot = room_fixture("host-closing", 0);
            snapshot.notifying_room = true;
            snapshot.state_index = 1;
            Task::batch([
                app.handle_message(Message::PollRoomResult(snapshot)),
                app.handle_message(Message::SelectTab(NavTab::Play)),
            ])
        }
        7 => capture_frame(id, dir.join("03-closing.png")),
        8 => {
            let mut snapshot = room_fixture("host-closing", 0);
            snapshot.releasing_room = true;
            snapshot.state_index = 1;
            app.handle_message(Message::PollRoomResult(snapshot))
        }
        9 => capture_frame(id, dir.join("04-releasing.png")),
        10 => {
            app.room_snap = room_fixture("host-ok", 3);
            app.host_close = Some(super::HostClose {
                id: "acceptance-only-room".into(),
                error: Some(crate::controller::CloseRoomError::Busy),
            });
            Task::none()
        }
        11 => capture_frame(id, dir.join("05-close-failure.png")),
        12 => {
            app.host_close = None;
            app.closing_view_at = None;
            let mut snapshot = room_fixture("host-ok", 3);
            snapshot.state_index = 2;
            app.update(Message::PollRoomResult(snapshot))
        }
        13 => {
            let lobby = super::RoomStatusSnapshot { state_index: 3, ..Default::default() };
            Task::batch([
                app.update(Message::PollRoomResult(lobby)),
                sequence(id, dir, "room-to-lobby", 18, 24),
            ])
        }
        14 => capture_frame(id, dir.join("06-lobby.png")),
        15..=29 => {
            use super::appearance::ThemePreset::{Midnight, Moss, Mulberry};
            let (theme, name) = [(Midnight, "midnight"), (Mulberry, "mulberry"), (Moss, "moss")][(step - 15) / 5];
            match (step - 15) % 5 {
                0 => Task::batch([
                    app.update(Message::SelectTheme(theme)),
                    app.update(Message::ClickShowJoin),
                ]),
                1 => capture_frame(id, dir.join(format!("join-{name}-empty.png"))),
                2 => app.update(Message::JoinTyped("K/7M2X9A4P".into())),
                3 => capture_frame(id, dir.join(format!("join-{name}-ready.png"))),
                _ => app.update(Message::DialogChoice(After::Dismiss)),
            }
        }
        _ => app.exit_program(),
    }
}

pub(super) fn step(
    app: &mut LanoriApp,
    id: window::Id,
    dir: &Path,
    step: usize,
) -> (u64, Task<Message>) {
    let capture = |name: &str| capture_frame(id, dir.join(name));
    let message = |app: &mut LanoriApp, message| app.handle_message(message);
    let skin = |app: &mut LanoriApp, action| message(app, Message::Skin(action));
    match step {
        24 => {
            let pick = app.skins.capture_pick(0);
            (1100, skin(app, pick))
        }
        25 => (240, capture("13-live-detail.png")),
        26 => (280, skin(app, SkinMessage::Back)),
        27 => (480, app.skins.capture_fixtures()),
        28..=57 => {
            let cycle = (step - 28) / 3;
            match (step - 28) % 3 {
                0 => {
                    let pick = app.skins.capture_pick(cycle % 6);
                    let choose = skin(app, pick);
                    if cycle == 0 {
                        (500, Task::batch([choose, sequence(id, dir, "skin-detail-in", 9, 50)]))
                    } else {
                        (if cycle == 5 { 130 } else { 360 }, choose)
                    }
                }
                1 => {
                    super::record_event(
                        "skin_detail_capture",
                        serde_json::json!({
                            "cycle": cycle + 1, "fixture": cycle % 6,
                            "detail_visible": app.skins.detail_open(),
                            "texture_ready": app.skins.capture_has_texture(),
                        }),
                    );
                    (
                        if cycle == 5 { 550 } else { 140 },
                        capture(&format!("detail-{:02}.png", cycle + 1)),
                    )
                }
                _ if cycle == 5 => (
                    260,
                    Task::batch([
                        capture("detail-slow-ready.png"),
                        Task::perform(tokio::time::sleep(Duration::from_millis(105)), |_| {
                            Message::Skin(SkinMessage::Back)
                        }),
                    ]),
                ),
                _ => {
                    let back = skin(app, SkinMessage::Back);
                    if cycle == 0 {
                        (480, Task::batch([back, sequence(id, dir, "skin-detail-out", 9, 50)]))
                    } else {
                        (245, back)
                    }
                }
            }
        }
        58..=77 => {
            let tab =
                [NavTab::Play, NavTab::Skins, NavTab::Settings, NavTab::About][(step - 58) % 4];
            super::record_event("tab_cycle", serde_json::json!({ "iteration": step - 57 }));
            let change = message(app, Message::SelectTab(tab));
            if step <= 61 {
                (440, Task::batch([
                    change, sequence(id, dir, &format!("dock-{}", step - 57), 9, 44)
                ]))
            } else {
                (145, change)
            }
        }
        78 => (260, message(app, Message::SelectTab(NavTab::Skins))),
        79 => (110, capture("search-00.png")),
        80 => (36, Task::batch([
            text_input::focus(text_input::Id::new("skin-query")),
            sequence(id, dir, "skin-search-open", 9, 45),
        ])),
        81 => (54, capture("search-01.png")),
        82 => (125, capture("search-02.png")),
        83 => (200, capture("search-03.png")),
        84 => (44, Task::batch([
            scroll_skins(495.0),
            sequence(id, dir, "skin-scroll-reveal", 12, 108),
        ])),
        85 => (235, capture("scroll-down-1-enter.png")),
        86 => (230, capture("scroll-down-1-rest.png")),
        87 => (55, scroll_skins(990.0)),
        88 => (220, capture("scroll-down-2-enter.png")),
        89 => (200, capture("scroll-down-2-rest.png")),
        90 => (55, scroll_skins(1900.0)),
        91 => (230, capture("scroll-down-3-enter.png")),
        92 => (220, capture("scroll-down-3-rest.png")),
        93 => (60, scroll_skins(1490.0)),
        94 => (220, capture("scroll-up-enter.png")),
        95 => (220, capture("scroll-up-rest.png")),
        96 => (200, Task::batch([
            scroll_skins(10000.0),
            sequence(id, dir, "skin-scrollbar-fade", 14, 90),
        ])),
        97 | 98 => {
            super::record_event(
                "skin_bottom_checkpoint",
                serde_json::json!({
                    "idle": step == 98, "offset": app.skins.capture_offset(),
                }),
            );
            if step == 97 {
                (1050, capture("scroll-bottom.png"))
            } else {
                (200, capture("scroll-bottom-idle.png"))
            }
        }
        99 => (340, message(app, Message::SelectTab(NavTab::Play))),
        100 => (180, capture("menu-closed.png")),
        101 => (38, Task::batch([
            message(app, Message::ToggleLogMenu),
            sequence(id, dir, "log-open", 12, 44),
        ])),
        102 => (50, capture("menu-open-01.png")),
        103 => (55, capture("menu-open-02.png")),
        104 => (60, capture("menu-open-03.png")),
        105 => (265, capture("menu-open-04.png")),
        106 => (100, capture("menu-separated.png")),
        107 => (43, Task::batch([
            message(app, Message::ToggleLogMenu),
            sequence(id, dir, "log-return", 12, 44),
        ])),
        108 => (65, capture("menu-return-01.png")),
        109 => (63, capture("menu-return-02.png")),
        110 => (260, capture("menu-return-03.png")),
        111 => (100, capture("menu-return-04.png")),
        112..=131 => {
            super::record_event(
                "menu_toggle_cycle",
                serde_json::json!({ "iteration": step - 111 }),
            );
            let delay = if step % 4 == 0 { 88 } else { 410 };
            (delay, message(app, Message::ToggleLogMenu))
        }
        132 => (125, message(app, Message::CloseLogMenu)),
        133 => (320, message(app, Message::SelectTab(NavTab::Settings))),
        134 => (100, capture("settings-after-cycles.png")),
        135 => (420, Task::batch([
            app.open_dialog(super::DialogKind::Close),
            sequence(id, dir, "exit-open", 10, 43),
        ])),
        136 => (180, capture("exit-after-cycles.png")),
        137 => (410, Task::batch([
            message(app, Message::DialogChoice(After::Dismiss)),
            sequence(id, dir, "exit-close", 9, 43),
        ])),
        138 => (135, capture("exit-dismissed.png")),
        139 => (540, Task::batch([
            message(app, Message::SettingsSection(true)),
            sequence(id, dir, "settings-notifications", 11, 44),
        ])),
        140 => (120, capture("settings-notifications.png")),
        141 => (520, Task::batch([
            message(app, Message::SettingsSection(false)),
            sequence(id, dir, "settings-general", 11, 44),
        ])),
        142 => (510, Task::batch([
            message(app, Message::SelectTheme(super::appearance::ThemePreset::Midnight)),
            sequence(id, dir, "theme-midnight", 11, 75),
        ])),
        143 => (100, capture("theme-midnight.png")),
        144 => (3100, sequence(id, dir, "background-drift", 24, 125)),
        145 => (390, message(app, Message::SelectTab(NavTab::Play))),
        146 => (300, message(app, Message::PollRoomResult(room_fixture("host-scanning", 0)))),
        147 => (110, capture("fixture-host-waiting-lan.png")),
        148 => (550, message(app, Message::PollRoomResult(room_fixture("host-ok", 3)))),
        149 => (160, capture("fixture-host-room.png")),
        150 => (180, message(app, Message::PollRoomResult(room_fixture("host-ok", 4)))),
        151 => (160, capture("fixture-member-joined.png")),
        152 => (160, message(app, Message::PollRoomResult(room_fixture("host-ok", 2)))),
        153 => (160, capture("fixture-member-left.png")),
        154 => (460, Task::batch([
            message(app, Message::LeaveRoom),
            sequence(id, dir, "room-confirm-open", 10, 45),
        ])),
        155 => (190, capture("fixture-close-confirmation.png")),
        156 => (440, Task::batch([
            message(app, Message::DialogChoice(After::Dismiss)),
            sequence(id, dir, "room-confirm-close", 10, 43),
        ])),
        157 => (4100, Task::batch([
            message(app, Message::InviteCopied(true)),
            sequence(id, dir, "copy-toast", 24, 166),
        ])),
        158 => (290, message(app, Message::PollRoomResult(room_fixture("guest-starting", 0)))),
        159 => (160, capture("fixture-guest-connecting.png")),
        160 => (370, message(app, Message::PollRoomResult(room_fixture("guest-ok", 3)))),
        161 => (160, capture("fixture-guest-room.png")),
        162 => (370, Task::batch([
            message(app, Message::PollRoomResult(room_fixture("room-closed", 0))),
            sequence(id, dir, "room-closed", 9, 42),
        ])),
        163 => (160, capture("fixture-room-closed.png")),
        164 => (440, Task::batch([
            message(app, Message::PollRoomResult(super::RoomStatusSnapshot::default())),
            sequence(id, dir, "room-return", 9, 44),
        ])),
        165 => (180, capture("fixture-room-home.png")),
        166 => (350, message(app, Message::PollRoomResult(room_fixture("exception", 0)))),
        167 => (180, capture("fixture-room-disconnected.png")),
        168 => (400, message(app, Message::PollRoomResult(super::RoomStatusSnapshot::default()))),
        169 => (450, message(app, Message::ClickShowJoin)),
        170 => (320, message(app, Message::JoinTyped("AAA".into()))),
        171 => (260, message(app, Message::SubmitJoinRoom)),
        172 => (220, capture("invalid-room-invite.png")),
        173 => (330, message(app, Message::DialogChoice(After::Dismiss))),
        174 => (380, app.open_dialog(super::DialogKind::PortMap)),
        175 => (160, capture("port-map-permission.png")),
        176 => (320, message(app, Message::DialogChoice(After::Dismiss))),
        177 => (370, message(app, Message::SelectTab(NavTab::Skins))),
        178 => (460, skin(app, SkinMessage::Source(skins::Source::Minecraft))),
        179 => (550, capture("skin-minecraft-query.png")),
        _ => (0, Task::none()),
    }
}
