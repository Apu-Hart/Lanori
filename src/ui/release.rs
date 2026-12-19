use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use iced::widget::{Space, button, column, container, row, stack, text};
use iced::{Alignment, Border, Color, Element, Length, Task, task};
use crate::renderer::diagnostics::record_event;

use crate::release_channel::{self as channel, Announcement, Channel, Level, Offered, Policy};

use super::icons::{IconKind, icon_canvas};
use super::settings_menu::{self, SettingsMenu};
use super::{Message, LanoriApp, appearance::Visual, dialog, motion, theme};

const REFRESH_PERIOD: Duration = Duration::from_millis(850);
const READ_TIME: Duration = Duration::from_secs(6);
const CONFIRM_FADE: Duration = Duration::from_millis(160);

#[derive(Debug, Clone)]
pub enum Event {
    Start,
    Manual,
    Found(Instant, Result<Option<Offered>, String>, bool),
    Notices(Instant, Result<Vec<Announcement>, String>),
    SettingMenu(bool),
    DismissSettingMenu,
    Policy(bool, Policy),
    Recorded(Result<(), String>),
    #[cfg(windows)]
    Prepared(Result<channel::install::Prepared, String>),
    Health(Option<String>, Option<String>),
}

#[derive(Default)]
pub(super) struct ReleaseUi {
    checking: Option<(Instant, task::Handle)>,
    checking_notices: Option<(Instant, task::Handle)>,
    notice_request_started: Option<Instant>,
    notice_first_frame: bool,
    update_failed: bool,
    notices_failed: bool,
    offered: Option<Offered>,
    manual_offer: bool,
    notices: VecDeque<Announcement>,
    notice_opened: Option<Instant>,
    notice_visible: Duration,
    notice_enabled_at: Option<Instant>,
    writing_receipt: bool,
    setting_menu: SettingsMenu,
    dismissed: Option<String>,
    download: Option<(Arc<AtomicU64>, u64)>,
    #[cfg(windows)]
    prepared: Option<channel::install::Prepared>,
    pub installing: bool,
    success: Option<(String, Instant)>,
    island: motion::Spring,
}

impl ReleaseUi {
    pub fn moving(&self) -> bool {
        self.island.frame.is_some() || self.setting_menu.moving() || self.notice_first_frame
            || self.notice_enabled_at.is_some_and(|at| at.elapsed() < CONFIRM_FADE)
    }

    pub fn checking(&self) -> bool {
        self.checking.is_some()
    }

    pub fn refresh_angle(&self, now: Instant) -> f32 {
        self.checking.as_ref().map_or(0.0, |(started, _)| {
            let turns = now.saturating_duration_since(*started).as_secs_f64()
                / REFRESH_PERIOD.as_secs_f64();
            (turns.fract() * std::f64::consts::TAU) as f32
        })
    }

    pub fn cancel_checks(&mut self) {
        self.checking = None;
        self.checking_notices = None;
    }

    pub fn record_notice_first_frame(&mut self, now: Instant) {
        if self.notice_first_frame {
            self.notice_first_frame = false;
            if let Some(started) = self.notice_request_started {
                crate::logging!("release", @DEBUG "Announcement first frame in {} ms", now.saturating_duration_since(started).as_millis());
                record_event("announcement_first_frame", serde_json::json!({
                    "elapsed_ms": now.saturating_duration_since(started).as_secs_f64() * 1000.0,
                }));
            }
        }
    }

    pub fn tick_needed(&self, announcement_open: bool) -> bool {
        (announcement_open && self.notice_opened.is_some())
            || self.download.is_some()
            || self.installing
            || self.success.is_some()
    }

    pub fn advance(&mut self, now: Instant) {
        self.island.advance(now);
        self.setting_menu.advance(now);
    }

    pub fn notice_ready(&self, now: Instant) -> bool {
        !self.writing_receipt && self.notice_elapsed(now) >= READ_TIME
    }

    fn notice_elapsed(&self, now: Instant) -> Duration {
        self.notice_visible
            + self.notice_opened.map_or(Duration::ZERO, |at| now.saturating_duration_since(at))
    }

    pub fn notice_needs_frame(&self) -> bool {
        self.notice_opened.is_none() && self.notice_visible < READ_TIME
    }

    fn notice_label(&self, now: Instant) -> String {
        let remaining = READ_TIME.saturating_sub(self.notice_elapsed(now));
        if remaining.is_zero() {
            "确定".into()
        } else {
            let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
            format!("确定 ({seconds}s)")
        }
    }

    pub fn update_notice_visibility(&mut self, visible: bool, frame: bool, now: Instant) {
        if visible {
            if frame && self.notice_needs_frame() {
                self.notice_opened = Some(now);
            }
            if self.notice_enabled_at.is_none() && self.notice_ready(now) {
                self.notice_visible = READ_TIME;
                self.notice_opened = None;
                self.notice_enabled_at = Some(now);
            }
        } else if let Some(started) = self.notice_opened.take() {
            self.notice_visible += now.saturating_duration_since(started);
        }
    }

    fn pending(&self) -> bool {
        #[cfg(windows)]
        {
            self.prepared.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
}

impl LanoriApp {
    pub(super) fn release_event(&mut self, event: Event) -> Task<Message> {
        let animate = self.motion_enabled();
        match event {
            Event::Start | Event::Manual => {
                let manual = matches!(event, Event::Manual);
                if self.exit_pending {
                    return Task::none();
                }
                let do_update = !self.release.checking()
                    && (manual || self.config.update_policy != Policy::Off)
                    && self.release.offered.is_none()
                    && self.release.download.is_none()
                    && !self.release.pending()
                    && !self.release.installing;
                let do_notices = !manual
                    && self.release.checking_notices.is_none()
                    && self.config.announcement_policy != Policy::Off;
                if !do_update && !do_notices {
                    return Task::none();
                }
                let configured = match Channel::configured() {
                    Ok(Some(channel)) => channel,
                    Ok(None) => {
                        if manual {
                            self.toasts
                                .push("尚未配置正式更新源", super::ToastKind::Info, None);
                        }
                        return Task::none();
                    }
                    Err(error) => {
                        crate::logging!("Release", @WARN "Invalid release configuration: {error}");
                        if do_update && (manual || !self.release.update_failed) {
                            self.release.update_failed = true;
                            self.toasts.push("检查更新失败", super::ToastKind::Error, None);
                        }
                        if do_notices && !self.release.notices_failed {
                            self.release.notices_failed = true;
                            self.toasts.push("公告加载失败", super::ToastKind::Error, None);
                        }
                        return Task::none();
                    }
                };
                let started = Instant::now();
                let update = if do_update {
                    let channel = configured.clone();
                    let (request, handle) = Task::perform(async move {
                        #[cfg(windows)]
                        if !manual && tokio::task::spawn_blocking(channel::install::has_install_error)
                            .await.unwrap_or(true)
                        {
                            return Ok(None);
                        }
                        channel.latest().await
                    }, move |result| Message::Release(Event::Found(started, result, manual)))
                        .abortable();
                    self.release.checking = Some((started, handle.abort_on_drop()));
                    request
                } else {
                    Task::none()
                };
                let notices = if do_notices {
                    let (request, handle) = Task::perform(
                        async move { configured.announcements().await },
                        move |result| Message::Release(Event::Notices(started, result)),
                    ).abortable();
                    self.release.checking_notices = Some((started, handle.abort_on_drop()));
                    request
                } else {
                    Task::none()
                };
                Task::batch([notices, update])
            }
            Event::Found(started, result, manual) => {
                if !self.release.checking.as_ref().is_some_and(|(current, _)| *current == started) {
                    return Task::none();
                }
                self.release.checking = None;
                let first_failure = result.is_err() && !self.release.update_failed;
                self.release.update_failed = result.is_err();
                match result {
                    Ok(Some(offer))
                        if (manual || self.config.update_policy.permits(offer.update.level))
                            && (manual
                                || self.release.dismissed.as_deref()
                                    != Some(&offer.update.version)) =>
                    {
                        self.release.offered = Some(offer);
                        self.release.manual_offer = manual;
                    }
                    Ok(None) if manual => {
                        self.toasts
                            .push("当前已是最新版本", super::ToastKind::Info, None)
                    }
                    Err(error) => {
                    crate::logging!("release", @WARN "Update check failed: {}", channel::diagnostic_code(&error));
                        if manual || (first_failure && self.config.update_policy != Policy::Off) {
                            self.toasts.push("检查更新失败", super::ToastKind::Error, None);
                        }
                    }
                    _ => {}
                }
                Task::none()
            }
            Event::Notices(started, result) => {
                if !self.release.checking_notices.as_ref().is_some_and(|(current, _)| *current == started) {
                    return Task::none();
                }
                self.release.checking_notices = None;
                crate::logging!("release", @DEBUG "Announcement reached UI in {} ms", started.elapsed().as_millis());
                record_event("announcement_ui_received", serde_json::json!({
                    "elapsed_ms": started.elapsed().as_secs_f64() * 1000.0,
                    "ok": result.is_ok(),
                }));
                match result {
                    Ok(notices) => {
                        self.release.notices_failed = false;
                        for notice in notices {
                            let key = notice.receipt_key();
                            if self.config.announcement_policy.permits(notice.level)
                                && !self.config.read_announcements.contains(&key)
                                && !self.release.notices.iter().any(|pending| pending.receipt_key() == key)
                            {
                                if self.release.notices.is_empty() {
                                    self.release.notice_request_started = Some(started);
                                }
                                self.release.notices.push_back(notice);
                            }
                        }
                    }
                    Err(error) => {
                        crate::logging!("release", @WARN "Announcement check failed: {}", channel::diagnostic_code(&error));
                        if self.config.announcement_policy != Policy::Off && !self.release.notices_failed {
                            self.release.notices_failed = true;
                            self.toasts.push("公告加载失败", super::ToastKind::Error, None);
                        }
                    }
                }
                Task::none()
            }
            Event::SettingMenu(announcement) => {
                if self.active_tab == super::NavTab::Settings
                    && self.notification_settings
                    && self.dialog.is_none()
                {
                    self.release.setting_menu.toggle(announcement, animate);
                }
                Task::none()
            }
            Event::DismissSettingMenu => {
                self.release.setting_menu.close(animate);
                Task::none()
            }
            Event::Policy(announcement, policy) => {
                if !self.release.setting_menu.accepts(announcement) {
                    return Task::none();
                }
                self.release.setting_menu.close(animate);
                let old = if announcement {
                    self.config.announcement_policy
                } else {
                    self.config.update_policy
                };
                if policy == Policy::Off && old != Policy::Off {
                    return self.open_dialog(dialog::Kind::DisableReleaseFeed(announcement));
                }
                self.set_release_policy(announcement, policy);
                Task::none()
            }
            Event::Recorded(result) => {
                self.release.writing_receipt = false;
                match result {
                    Ok(()) => {
                        if let Some(notice) = self.release.notices.pop_front() {
                            self.config.read_announcements.insert(notice.receipt_key());
                            self.release.notice_opened = None;
                            self.release.notice_visible = Duration::ZERO;
                            self.release.notice_enabled_at = None;
                        }
                    }
                    Err(error) => self.toasts.push(error, super::ToastKind::Error, None),
                }
                Task::none()
            }
            #[cfg(windows)]
            Event::Prepared(result) => {
                self.release.download = None;
                match result {
                    Ok(prepared) => self.release.prepared = Some(prepared),
                    Err(error) => {
                        self.release.island.set(false, animate);
                        crate::logging!("release", @WARN "Update download or staging failed: {}", channel::diagnostic_code(&error));
                        self.toasts.push("更新下载失败", super::ToastKind::Error, None);
                    }
                }
                self.release_maintenance(Instant::now())
            }
            Event::Health(version, error) => {
                if let Some(version) = version {
                    self.release.success = Some((version, Instant::now()));
                    self.release.island.set(true, animate);
                }
                if let Some(error) = error {
                    crate::logging!("release", @ERROR "Update installation status: {}", channel::diagnostic_code(&error));
                    self.toasts.push("更新安装失败", super::ToastKind::Error, None);
                }
                Task::none()
            }
        }
    }

    pub(super) fn present_release(&mut self) -> Task<Message> {
        if self.dialog.is_some()
            || self.window_id.is_none()
            || self.window_hidden
            || self.window_minimized
            || self.onboarding.blocks_main()
            || self.startup_locked()
            || self.exit_pending
            || self.release.writing_receipt
        {
            return Task::none();
        }
        if !self.release.notices.is_empty() {
            self.release.notice_first_frame = true;
            return self.open_dialog(dialog::Kind::Announcement);
        }
        self.release.notice_first_frame = false;
        if self.release.offered.is_some() {
            return self.open_dialog(dialog::Kind::ReleaseUpdate);
        }
        Task::none()
    }

    pub(super) fn release_maintenance(&mut self, now: Instant) -> Task<Message> {
        if self
            .release
            .success
            .as_ref()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= Duration::from_secs(5))
        {
            if self.release.island.open {
                self.release.island.set(false, self.motion_enabled());
            }
            if self.release.island.frame.is_none() {
                self.release.success = None;
            }
        }
        #[cfg(windows)]
        if self.release.prepared.is_some()
            && !self.release.installing
            && !self.room_start_pending
            && !self.exit_pending
            && self.exit_save_error.is_none()
            && self.dialog.is_none()
            && self.room_snap.state_name == "waiting"
            && let Some(state) =
                crate::controller::AppState::try_acquire_for(Duration::from_millis(4))
            && matches!(state.as_ref(), crate::controller::AppState::Waiting)
        {
            let (index, sharing) = state.index();
            self.release.installing = true;
            drop(state);
            return self.exit_with_room(Some(index - sharing));
        }
        Task::none()
    }

    #[cfg(windows)]
    pub(super) fn launch_prepared_release(&mut self) -> bool {
        let Some(prepared) = self.release.prepared.take() else {
            return true;
        };
        match prepared.launch() {
            Ok(()) => true,
            Err(error) => {
                self.release.installing = false;
                self.exit_pending = false;
                self.release.island.set(false, self.motion_enabled());
                self.toasts.push(
                    format!("无法启动安装：{error}"),
                    super::ToastKind::Error,
                    None,
                );
                false
            }
        }
    }

    pub(super) fn dismiss_offer(&mut self) {
        self.release.dismissed = self
            .release
            .offered
            .take()
            .map(|offer| offer.update.version);
    }

    pub(super) fn begin_release_download(&mut self) -> Task<Message> {
        #[cfg(windows)]
        if let Some(offer) = self.release.offered.take() {
            if let Ok(Some(channel)) = Channel::configured() {
                let progress = Arc::new(AtomicU64::new(0));
                self.release.download = Some((Arc::clone(&progress), offer.update.size));
                self.release.island.set(true, self.motion_enabled());
                return Task::perform(
                    async move { channel::install::prepare(&channel, &offer, &progress).await },
                    |result| Message::Release(Event::Prepared(result)),
                );
            }
        }
        Task::none()
    }

    pub(super) fn record_announcement(&mut self) -> Task<Message> {
        let Some(notice) = self.release.notices.front() else {
            return Task::none();
        };
        let id = notice.receipt_key();
        self.release.writing_receipt = true;
        self.release.notice_visible = READ_TIME;
        self.release.notice_opened = None;
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    crate::storage::record_announcement(&crate::APP_PATHS, &id)
                })
                .await
                .map_err(|e| e.to_string())?
            },
            |result| Message::Release(Event::Recorded(result)),
        )
    }

    pub(super) fn set_release_policy(&mut self, announcement: bool, policy: Policy) {
        if announcement {
            self.config.announcement_policy = policy;
            if policy == Policy::Off {
                self.release.checking_notices = None;
                self.release.notices_failed = false;
            }
            self.release
                .notices
                .retain(|notice| policy.permits(notice.level));
        } else {
            self.config.update_policy = policy;
            if !self.release.manual_offer
                && self
                    .release
                    .offered
                    .as_ref()
                    .is_some_and(|offer| !policy.permits(offer.update.level))
            {
                self.release.offered = None;
            }
        }
        self.persist_config();
    }

    pub(super) fn dismiss_setting_menu(&mut self) {
        self.release.setting_menu.close(false);
    }

    pub(super) fn release_setting(
        &self, announcement: bool, page_offset: iced::Vector, opacity: f32,
    ) -> Element<'_, Message> {
        let active = if announcement {
            self.config.announcement_policy
        } else {
            self.config.update_policy
        };
        let label = |policy| match (announcement, policy) {
            (true, Policy::All) => "显示所有公告",
            (true, Policy::Important) => "仅显示重要公告",
            (true, Policy::Off) => "关闭公告",
            (false, Policy::All) => "有新版本时提示更新",
            (false, Policy::Important) => "仅提示重要更新",
            (false, Policy::Off) => "关闭自动检查更新",
        };
        let (name, icon) = if announcement {
            ("软件公告", IconKind::Bell)
        } else {
            ("软件更新", IconKind::Refresh)
        };
        let visual = self.visual();
        let trigger = button(
            row![
                text(label(active)).size(13).width(Length::Fill),
                super::icons::moving_icon(IconKind::ChevronDown, 13.0, visual.accent, super::icons::IconMotion {
                    angle: std::f32::consts::PI * self.release.setting_menu.arrow(announcement, Instant::now()),
                    opacity,
                    ..Default::default()
                }),
            ]
            .spacing(8)
            .height(Length::Fill)
            .align_y(Alignment::Center),
        )
        .width(settings_menu::WIDTH)
        .height(36)
        .padding([0, 12])
        .style(move |theme, status| theme::button_opacity(theme::outlined_button(theme, status), opacity))
        .on_press(Message::Release(Event::SettingMenu(announcement)));

        let options = || {
            let mut options = column![].width(Length::Fill);
            for policy in [Policy::All, Policy::Important, Policy::Off] {
                let selected = policy == active;
                let mut contents = row![text(label(policy)).size(13).width(Length::Fill)]
                    .height(Length::Fill)
                    .align_y(Alignment::Center);
                if selected {
                    contents = contents.push(icon_canvas(IconKind::Check, 14.0, visual.accent));
                }
                options = options.push(
                    button(contents)
                        .width(Length::Fill)
                        .height(settings_menu::ROW_HEIGHT)
                        .padding([0, 10])
                        .style(move |theme: &iced::Theme, status| {
                            let alpha = match status {
                                button::Status::Hovered | button::Status::Pressed if selected => 0.24,
                                _ if selected => 0.18,
                                button::Status::Hovered | button::Status::Pressed => 0.10,
                                _ => 0.0,
                            };
                            button::Style {
                                background: Some(Color { a: alpha, ..theme.palette().primary }.into()),
                                border: Border::default().rounded(8.0),
                                text_color: theme::TEXT_PRIMARY,
                                ..Default::default()
                            }
                        })
                        .on_press(Message::Release(Event::Policy(announcement, policy))),
                );
            }
            container(options).width(Length::Fill).padding(settings_menu::PADDING).into()
        };
        let menu = self.release.setting_menu.attach(
            announcement,
            trigger.into(),
            options,
            visual.glass,
            page_offset,
        );
        row![
            super::settings::settings_icon(icon, 17.0, visual.accent, opacity),
            text(name).size(14),
            Space::with_width(Length::Fill),
            menu,
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .into()
    }

    pub(super) fn release_panel_width(&self, kind: dialog::Kind) -> f32 {
        let body = match kind {
            dialog::Kind::ReleaseUpdate => self
                .release
                .offered
                .as_ref()
                .map(|offer| offer.update.notes.as_str()),
            dialog::Kind::Announcement => self
                .release
                .notices
                .front()
                .map(|notice| notice.body.as_str()),
            _ => None,
        };
        let Some(body) = body else { return 570.0 };
        let widest = body
            .lines()
            .map(|line| {
                line.chars()
                    .take(105)
                    .map(|ch| if ch.is_ascii() { 7 } else { 14 })
                    .sum::<u32>()
            })
            .max()
            .unwrap_or(0);
        (widest as f32 + 100.0).clamp(455.0, 725.0)
    }

    pub(super) fn view_release_panel(
        &self,
        kind: dialog::Kind,
        now: Instant,
    ) -> (Element<'_, Message>, Element<'_, Message>) {
        let visual = self.visual();
        match kind {
            dialog::Kind::ReleaseUpdate => {
                let Some(offer) = self.release.offered.as_ref() else {
                    return (Space::new(0, 0).into(), Space::new(0, 0).into());
                };
                channel_panel(
                    "Lanori 更新",
                    Some(format!("{} → {}", channel::VERSION, offer.update.version)),
                    &offer.update.notes,
                    visual.accent,
                    self.window_height,
                    self.motion_enabled(),
                    release_actions(
                        "立即更新",
                        dialog::After::DownloadRelease,
                        "取消",
                        dialog::After::DismissRelease,
                        false,
                        self.motion_enabled(),
                    ),
                )
            }
            dialog::Kind::Announcement => {
                let Some(notice) = self.release.notices.front() else {
                    return (Space::new(0, 0).into(), Space::new(0, 0).into());
                };
                let ready = self.release.notice_ready(now);
                let enable = if self.motion_enabled() {
                    self.release.notice_enabled_at.map_or(0.0, |at| {
                        motion::ease_out(motion::progress(at, now, CONFIRM_FADE))
                    })
                } else {
                    f32::from(ready)
                };
                let label = self.release.notice_label(now);
                let control = button(container(text(label).size(14)).center(Length::Fill))
                    .width(116)
                    .height(34)
                    .padding(0)
                    .style(move |theme, status| {
                        let mut style = theme::outlined_button(theme, status);
                        style.text_color = super::appearance::mix(
                            theme::TEXT_SECONDARY, theme::TEXT_PRIMARY, enable,
                        );
                        style.border.color.a = 0.44 + (style.border.color.a - 0.44) * enable;
                        style
                    })
                    .animate_border(self.motion_enabled())
                    .on_press_maybe(
                        ready.then_some(Message::DialogChoice(dialog::After::ReadAnnouncement)),
                    );
                let tone = match notice.level {
                    Level::Normal => visual.accent,
                    Level::Important => theme::WARNING,
                    Level::Security => theme::DANGER,
                };
                channel_panel(
                    &notice.title,
                    None,
                    &notice.body,
                    tone,
                    self.window_height,
                    self.motion_enabled(),
                    container(control)
                        .align_x(Alignment::End)
                        .width(Length::Fill)
                        .into(),
                )
            }
            dialog::Kind::DisableReleaseFeed(announcement) => {
                let body = if announcement {
                    "关闭公告后，你将无法及时收到公共节点维护、服务异常及安全问题等通知。\n\n如果不想受到普通公告打扰，建议选择仅显示重要公告。"
                } else {
                    "关闭更新检查后，即使软件出现严重漏洞或联机故障，你也无法及时收到修复版本的提醒。\n\n如果只是觉得更新提示太频繁，建议选择仅提示重要更新。"
                };
                channel_panel(
                    "警告",
                    None,
                    body,
                    theme::DANGER,
                    self.window_height,
                    self.motion_enabled(),
                    release_actions(
                        "我知道我在做什么",
                        dialog::After::DisableReleaseFeed(announcement),
                        "取消",
                        dialog::After::Dismiss,
                        true,
                        self.motion_enabled(),
                    ),
                )
            }
            _ => unreachable!("release dialog"),
        }
    }

    pub(super) fn release_island(&self, visual: Visual) -> Option<Element<'_, Message>> {
        let progress = self.release.island.position.clamp(0.0, 1.0);
        if progress <= 0.0 {
            return None;
        }
        let (label, fraction, tone, icon) = if let Some((version, _)) = &self.release.success {
            (
                format!("已更新到 {version}"),
                None,
                theme::SUCCESS,
                IconKind::Check,
            )
        } else if let Some((loaded, total)) = &self.release.download {
            let p = (loaded.load(Ordering::Relaxed) as f32 / *total as f32).clamp(0.0, 1.0);
            let label = if p >= 1.0 {
                "正在校验".into()
            } else {
                format!("正在下载更新　{:.0}%", p * 100.0)
            };
            (label, Some(p), visual.accent, IconKind::CloudDownload)
        } else if self.release.installing {
            (
                "正在安装更新".into(),
                None,
                visual.accent,
                IconKind::CloudDownload,
            )
        } else if self.release.pending() {
            (
                if self.room_snap.state_name == "waiting" {
                    "正在安装更新".into()
                } else {
                    "等待联机结束".into()
                },
                None,
                visual.accent,
                IconKind::CloudDownload,
            )
        } else {
            return None;
        };
        let (width, height) = motion::menu_capsule(progress, 184.0, 40.0);
        let glass = crate::renderer::glass_shader::glass_capsule(
            width,
            height,
            (height * 0.5).min(20.0),
            visual.glass,
            0.9,
            9,
        );
        let mut panel = stack![glass].width(width).height(height);
        if progress > 0.76 {
            let content = row![icon_canvas(icon, 15.0, tone), text(label).size(12)]
                .spacing(6)
                .align_y(Alignment::Center);
            let mut body = column![content].spacing(3).align_x(Alignment::Center);
            if let Some(fraction) = fraction {
                body = body.push(
                    container(Space::new(114.0 * fraction, 2.0)).style(move |_| border_line(tone)),
                );
            }
            panel = panel.push(container(body).center(Length::Fill));
        }
        Some(
            container(panel)
                .width(Length::Fill)
                .align_x(Alignment::Center)
                .padding(iced::Padding {
                    top: 7.0,
                    ..iced::Padding::ZERO
                })
                .into(),
        )
    }
}

fn border_line(color: Color) -> container::Style {
    container::Style {
        background: Some(color.into()),
        border: Border::default().rounded(2.0),
        ..Default::default()
    }
}

fn channel_panel<'a>(
    title: &'a str,
    subtitle: Option<String>,
    body: &'a str,
    tone: Color,
    height: f32,
    animate: bool,
    actions: Element<'a, Message>,
) -> (Element<'a, Message>, Element<'a, Message>) {
    let mut contents = column![
        text(title).size(22),
        container(Space::new(Length::Fill, 1)).style(move |_| border_line(tone))
    ]
    .spacing(10)
    .width(Length::Fill);
    if let Some(subtitle) = subtitle {
        contents = contents.push(text(subtitle).size(14).color(theme::TEXT_SECONDARY));
    }
    let prose = text(body).size(14).line_height(1.36).width(Length::Fill);
    let body = contents.push(
        container(super::scroll::vertical(prose, Length::Shrink, animate))
            .max_height((height - 218.0).max(100.0)),
    );
    (body.into(), actions)
}

fn release_actions<'a>(
    first: &'static str,
    accept: dialog::After,
    second: &'static str,
    decline: dialog::After,
    danger: bool,
    animate: bool,
) -> Element<'a, Message> {
    container(
        row![
            button(first)
                .padding([7, 12])
                .style(if danger {
                    theme::outlined_danger
                } else {
                    theme::outlined_button
                })
                .animate_border(animate)
                .on_press(Message::DialogChoice(accept)),
            button(second)
                .padding([7, 12])
                .style(theme::outlined_button)
                .animate_border(animate)
                .on_press(Message::DialogChoice(decline)),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .align_x(Alignment::End)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announcement_requires_six_elapsed_seconds() {
        let opened = Instant::now();
        let mut release = ReleaseUi {
            notice_opened: Some(opened),
            ..ReleaseUi::default()
        };
        assert!(!release.notice_ready(opened + Duration::from_millis(5_999)));
        assert!(release.notice_ready(opened + READ_TIME));
        release.writing_receipt = true;
        assert!(!release.notice_ready(opened + READ_TIME));
    }
}
