//! Desktop UI root: state orchestration, on-demand VSync animations, event subscriptions, async I/O, and live GPU glass

mod about;
const NICKNAME_ERROR: &str = "请输入有效的2-6名字";
#[cfg(feature = "ui-acceptance")]
mod acceptance;
pub(crate) mod appearance;
mod chrome;
mod dialog;
mod dialogs;
pub mod dock;
mod home;
mod join_input;
mod kick;
mod loader;
pub mod icons;
mod log_menu;
pub(crate) mod logo;
pub(crate) mod motion;
pub(crate) mod onboarding;
mod relay_budget;
mod room_view;
mod room_panel;
mod release;
mod settings;
mod settings_menu;
mod scroll;
mod skin_browser;
pub mod theme;
pub mod toast;

use crate::app::config_store::ConfigStore;
use crate::config::AppConfig;
use crate::controller::{self, Room};
use crate::identity::{IdentityLoadStatus, LocalIdentity};
use crate::platform::{
    GlassBackdropMode, MAIN_WINDOW_TITLE, TrayAction, apply_window_backdrop, bind_main_window,
    current_rss_mb, load_ui_font, open_directory_in_explorer,
    open_external_https_url, reduced_motion, refresh_window_theme_icon, set_tray_appearance,
    start_system_tray, stop_system_tray,
    take_tray_receiver,
};
#[cfg(feature = "ui-acceptance")]
use crate::platform::main_window_visible;
use crate::platform::window_frame::TITLE_SIDE_INSET;
use crate::renderer::diagnostics::{detect_render_backend, perf_enabled, record_event};
use crate::renderer::glass_shader::{FocusRegions, ambient_backdrop, modal_glass_backdrop};
use crate::room_controller::{
    DEFAULT_ROOM_CAPACITY, MAX_ROOM_CAPACITY, MIN_ROOM_CAPACITY,
    RoomConfig, Roster, edit_room_name, room_name_error, sanitize_room_name,
};
use crate::ui::dialog::{After as DialogAfter, Dialog, Kind as DialogKind, Phase as DialogPhase};
use crate::ui::dialogs::RelayModalState;
use crate::ui::dock::{NavTab, floating_dock};
use crate::ui::toast::{ToastKind, ToastMessage, ToastQueue};
use crate::{APP_PATHS, easytier};
use iced::futures::SinkExt;
use iced::keyboard::{self, Key, Location, key::Named};
use iced::widget::{Space, column, container, stack, text_input};
use iced::{
    Element, Event, Length, Padding, Subscription, Task, window,
};
use serde_json::{Value, json};
use self::join_input::JoinError;
use self::onboarding::{Experience, Guide, GuideStatus, GuideTick, Scene, Target, Welcome};
#[cfg(feature = "ui-acceptance")]
use std::path::PathBuf;
use std::time::{Duration, Instant};

const PAGE_DURATION: Duration = Duration::from_millis(310);
const INTRO_DURATION: Duration = Duration::from_millis(900);
const FIRST_DOCK_DURATION: Duration = Duration::from_millis(240);
const MAIN_ROW_GAP: f32 = 11.0;
const MAIN_BOTTOM_PADDING: f32 = 13.0;
const DOCK_TOP_PADDING: f32 = 4.0;
const ROOM_FEEDBACK_DURATION: Duration = Duration::from_millis(345);


pub fn run_native_app() -> iced::Result {
    let platform_font = load_ui_font();
    let (config, writable) = AppConfig::load(&APP_PATHS);
    let win_size = std::env::var("TERRALINK_WINDOW_SIZE")
        .ok()
        .and_then(|s| {
            let (w, h) = s.split_once('x')?;
            Some(iced::Size::new(
                w.parse::<f32>().ok()?.clamp(680.0, 2560.0),
                h.parse::<f32>().ok()?.clamp(500.0, 1440.0),
            ))
        })
        .unwrap_or_else(|| iced::Size::new(980.0, 650.0));

    let mut settings = window::Settings {
        decorations: false,
        size: win_size,
        min_size: Some(iced::Size::new(680.0, 500.0)),
        position: window::Position::Centered,
        exit_on_close_request: false,
        ..Default::default()
    };
    if let Some(image) = logo::system_image(config.appearance.theme, 256) {
        let (width, height) = image.dimensions();
        settings.icon = window::icon::from_rgba(image.into_raw(), width, height).ok();
    }

    let scale_factor = crate::platform::ui_scale();
    #[cfg(feature = "ui-acceptance")]
    let scale_factor = if std::env::var_os("TERRALINK_JOIN_INPUT_CAPTURE").is_some() {
        std::env::var("TERRALINK_JOIN_CAPTURE_SCALE").ok().and_then(|value| value.parse().ok())
            .filter(|scale| (0.5..=2.5).contains(scale)).unwrap_or(scale_factor)
    } else {
        scale_factor
    };
    iced::application(MAIN_WINDOW_TITLE, LanoriApp::update, LanoriApp::view)
        .theme(|app: &LanoriApp| app.visual().iced_theme())
        .window(settings)
        .subscription(LanoriApp::subscription)
        .scale_factor(move |_| scale_factor)
        .default_font(platform_font.family)
        .font(platform_font.bytes)
        .run_with(move || LanoriApp::new(config, writable))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct E2eAlertView {
    peer_id: Option<u32>,
    endpoint: Option<String>,
    expected_fp: String,
    observed_fp: String,
}

#[derive(Clone, Debug)]
pub enum JoinKey {
    Move(bool),
    Delete(bool),
    SelectAll,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RoomStatusSnapshot {
    pub(super) state_name: String,
    pub(super) room_code: Option<String>,
    pub(super) room_id: Option<String>,
    relay_session: Option<u64>,
    relay_revision: u64,
    lifecycle_id: Option<String>,
    notifying_room: bool,
    releasing_room: bool,
    state_index: u32,
    attempt: Option<u32>,
    state_generation: u32,
    nickname_pending: bool,
    pub(super) guest_url: Option<String>,
    pub(super) players: Vec<String>,
    pub(super) relay_allow: bool,
    pub(super) relay_sync_state: String,
    #[allow(dead_code)]
    pub(super) relay_sync_warning: Option<String>,
    pub(super) relay_rate_mib_s: f64,
    relay_link_busy: bool,
    pub(super) e2e_alert: Option<E2eAlertView>,
    pub(super) exception_type: Option<u64>,
    pub(super) roster: Option<Roster>,
    pub(super) member_rtt_ms: std::collections::BTreeMap<String, f64>,
    pub(super) port_map_status_text: String,
    pub(super) egress_status_text: String,
    pub(super) network_adapters: Vec<crate::net::egress::NetworkAdapterInfo>,
}

impl RoomStatusSnapshot {
    fn relay_target(&self) -> Option<(String, u64)> {
        if !matches!(self.state_name.as_str(), "host-ok" | "guest-ok") {
            return None;
        }
        Some((self.room_id.clone()?, self.relay_session?))
    }

    fn in_nickname_room(&self, generation: u32) -> bool {
        self.state_generation == generation
            && matches!(self.state_name.as_str(), "host-ok" | "guest-ok")
    }
}

impl Default for RoomStatusSnapshot {
    fn default() -> Self {
        Self {
            state_name: "waiting".into(),
            room_code: None,
            room_id: None,
            relay_session: None,
            relay_revision: 0,
            lifecycle_id: None,
            notifying_room: false,
            releasing_room: false,
            state_index: 0,
            attempt: None,
            state_generation: 0,
            nickname_pending: false,
            guest_url: None,
            players: Vec::new(),
            relay_allow: false,
            relay_sync_state: "synced".into(),
            relay_sync_warning: None,
            relay_rate_mib_s: relay_budget::INITIAL_RATE,
            relay_link_busy: false,
            e2e_alert: None,
            exception_type: None,
            roster: None,
            member_rtt_ms: Default::default(),
            port_map_status_text: "已关闭".into(),
            egress_status_text: "自动".into(),
            network_adapters: Vec::new(),
        }
    }
}

struct RoomNickname {
    generation: u32,
    name: String,
    queued_at: Option<u32>,
}

#[cfg(feature = "ui-acceptance")]
struct CaptureScript {
    dir: PathBuf,
    step: usize,
    next_capture_at: Instant,
    motion_markers: u8,
    startup_recorded: bool,
    room_redesign: bool,
    join_input: bool,
    room_settings: bool,
    navigation: bool,
    navigation_frame: Option<Instant>,
}

#[cfg(feature = "ui-acceptance")]
struct BenchScript {
    step: usize,
    next_at: Instant,
    rapid_remaining: usize,
    phase_frame_count: u64,
}

struct LanoriApp {
    started_at: Instant,
    intro_started: Option<Instant>,
    intro_pending: bool,
    first_dock_started: Option<Instant>,
    startup_keys: Vec<(Key, Location)>,
    onboarding: Scene,
    window_minimized: bool,
    window_maximized: bool,
    last_title_press: Option<Instant>,
    active_tab: NavTab,
    dock_keyboard_focus: Option<NavTab>,
    dock_icon_motion: Option<dock::IconAnimation>,
    skins: skin_browser::SkinBrowser,
    log_menu: log_menu::LogMenu,
    logo_motion: Option<(Instant, f32)>,
    menu_cursor_x: f32,
    notification_settings: bool,
    settings_changed: Option<settings::SectionTransition>,
    nickname_input: String,
    nickname_saving: bool,
    room_nickname: Option<RoomNickname>,
    nickname_touched: bool,
    nickname_error_motion: dialogs::CreateErrorMotion,
    pending_dialog_focus: Option<DialogKind>,
    theme_preview: Option<appearance::ThemePreset>,
    theme_transition: Option<(Instant, appearance::Visual)>,
    window_width: f32,
    window_height: f32,
    window_measure_pending: bool,
    backdrop_mode: GlassBackdropMode,
    dwm_initialized: bool,
    backend_logged: bool,
    window_id: Option<window::Id>,
    window_hidden: bool,
    window_focused: bool,
    reduced_motion: bool,
    dialog: Option<Dialog>,
    exit_keyboard_focus: Option<bool>,
    page_transition: Option<(Instant, [f32; NavTab::ALL.len()], f32)>,
    dock_transition: Option<(Instant, f32, f32)>,
    room_flash: Option<(Instant, bool)>,

    // Frame-time telemetry, recorded only when `TERRALINK_PERF_LOG` is set
    last_anim_frame: Option<Instant>,
    total_anim_frames: u64,
    pending_action_start: Option<(&'static str, Instant)>,

    // Coalesced background config store, keeps disk I/O off the UI thread (｡•̀ᴗ-)✧
    config_store: ConfigStore,
    config: AppConfig,
    identity: Option<LocalIdentity>,
    identity_error: Option<String>,

    // Active room state
    room_snap: RoomStatusSnapshot,
    room_members: room_view::MemberList,
    room_poll_in_flight: bool,
    roster_refresh_pending: bool,
    close_room_id: Option<String>,
    close_room_pending: bool,
    host_close: Option<HostClose>,
    closing_view_at: Option<Instant>,
    closing_indicator_visible: bool,
    invite_copied_at: Option<Instant>,
    release: release::ReleaseUi,
    kick_prompt: Option<kick::KickPrompt>,
    room_settings: Option<RoomSettings>,
    play_transition: Option<home::PlayTransition>,
    room_flow_change: Option<dialogs::FlowChange>,
    room_panel_size: std::cell::Cell<room_panel::PanelSize>,
    room_flow_error: Option<&'static str>,
    departing_room: Option<(RoomStatusSnapshot, room_view::MemberList)>,
    room_name_input: String,
    create_error_motion: dialogs::CreateErrorMotion,
    dice: Option<(Instant, usize)>,
    exit_room: Option<(u32, &'static str)>,
    room_start_pending: bool,
    exit_pending: bool,
    exit_save_error: Option<String>,
    room_max_players: usize,
    join_input: join_input::JoinInput,
    join_generation: u64,
    join_attempt: Option<JoinAttempt>,
    cancelled_join_attempt: Option<u32>,
    relay_prompted_session: Option<u64>,
    relay_auto_session: Option<u64>,
    relay_saving: Option<bool>,
    relay_busy: bool,
    cached_relay_rate_mib_s: f64,
    relay_sample: Option<relay_budget::Sample>,
    relay_recovery_since: Option<Instant>,
    relay_sample_in_flight: bool,
    last_exception_notified: Option<u64>,

    // 5-second confirmation modal for mutual relay
    relay_modal: Option<RelayModalState>,



    toasts: ToastQueue,

    // Opt-in automation driver, always `None` in normal runs
    #[cfg(feature = "ui-acceptance")]
    capture_script: Option<CaptureScript>,
    #[cfg(feature = "ui-acceptance")]
    bench_script: Option<BenchScript>,

    // Cache network status in memory so `view()` never touches disk or syscalls
    network_adapters: Vec<crate::net::egress::NetworkAdapterInfo>,
    port_map_status_text: String,
    egress_status_text: String,
    _network_watcher: Option<crate::net::watcher::DesktopNetworkWatcher>,
}

#[derive(Clone, Copy, Default)]
struct JoinAttempt {
    controller_id: Option<u32>,
    cancelling: bool,
}

impl JoinAttempt {
    fn matches(self, snapshot: &RoomStatusSnapshot) -> bool {
        self.controller_id.is_some() && self.controller_id == snapshot.attempt
    }

    fn failure(self, snapshot: &RoomStatusSnapshot) -> Option<JoinError> {
        if self.cancelling || !self.matches(snapshot) {
            return None;
        }
        if matches!(snapshot.state_name.as_str(), "room-closed" | "room-game-ended") {
            return Some(JoinError::RoomClosed);
        }
        Some(match snapshot.exception_type? {
            13 => JoinError::RoomClosed,
            kind @ 6..=12 => JoinError::Other(room_exception_message(kind)),
            _ => JoinError::Other("连接失败"),
        })
    }
}

struct HostClose {
    id: String,
    error: Option<controller::CloseRoomError>,
}

struct RoomSettings {
    room_id: String,
    hosting: bool,
    name: String,
    capacity: usize,
    saving: bool,
    error: Option<&'static str>,
}

#[derive(Debug, Clone)]
pub enum Message {
    AnimationFrame(Instant),
    WelcomeChoose(Experience),
    GuideStep(bool),
    TimerMaintenance,
    PollRoomTick,
    Tray(TrayAction),
    #[cfg(feature = "ui-acceptance")]
    AutomationTick,
    WindowLocated(Option<window::Id>),
    RelayRateLoaded(f64),
    DialogChoice(DialogAfter),
    OpenKick { room_id: String, member_id: String },
    ConfirmKick,
    MemberActionDone { room: String, member: String, result: Result<(), &'static str> },
    JoinRoomStarted(u64, Option<u32>),
    JoinCancelFinished(u64),
    HostScanStarted(RoomStatusSnapshot),
    WindowEvent(window::Id, Event),
    WindowMeasured(iced::Size),
    ActivateTab(NavTab),
    SelectTab(NavTab),
    SelectTabByKey(NavTab),
    Skin(skin_browser::SkinMessage),
    DragWindow,
    MinimizeWindow,
    ToggleMaximize,
    CloseWindow,
    SelectTheme(appearance::ThemePreset),
    PreviewThemeEnter(appearance::ThemePreset),
    PreviewThemeExit(appearance::ThemePreset),
    SettingsSection(bool),
    DismissRoomFlowError,
    AboutLinkFocused(iced::advanced::widget::Id),
    NicknameChanged(String),
    SaveNickname,
    NicknameSaved(Option<u32>, String, Result<(), String>),
    RoomNicknameQueued(u32, Option<u32>),
    RosterChanged,
    AnimateLogo,
    OpenWindowMenu,
    ToggleLogMenu,
    CloseLogMenu,
    OpenExternalUrl(String),
    Toast(ToastMessage),
    CopyText(String, &'static str),
    CopyInvite(String),
    InviteCopied(bool),
    Release(release::Event),

    // Room messages
    ClickCreateRoom,
    RoomNameChanged(String),
    OpenRoomSettings,
    EditRoomSettingsName(String),
    EditRoomSettingsCapacity(i32),
    RoomSettingsSaved(String, Result<(u32, Roster), &'static str>),
    RollRoomName,
    ExitRoomFinished(bool),
    ExitFinished(Result<(), String>),
    AdjustRoomMaxPlayers(i32),
    ClickShowJoin,
    JoinTyped(String),
    JoinPaste(String),
    JoinKeyboardAction(JoinKey),
    JoinCellFocus(usize),
    JoinClipboardRead(u64, String),
    SubmitJoinRoom,
    LeaveRoom,
    RoomCloseFinished(bool),
    HostCloseFinished(String, Result<(), controller::CloseRoomError>),
    RetryHostClose,
    DismissHostCloseError,
    ReturnFromClosedRoom,
    PollRoomResult(RoomStatusSnapshot),
    SetRelayPreference(bool),
    RelayPreferenceSaved(Option<(String, u64)>, bool, Result<(), String>),
    ResetE2eTrustClicked,
    ResetE2eTrustDone(Result<(), String>),

    // Mutual relay modal and settings messages
    RelayModalConfirm,
    RelayModalDecline,
    SampleRelayBudget,
    RelayBudgetSampled((String, u64), Option<relay_budget::Sample>),
    TogglePortMapInSettings,
    NetworkAdaptersLoaded(Vec<crate::net::egress::NetworkAdapterInfo>, String, String),
    RelayPolicyDone(u64, Result<Value, (u16, String, String)>),

    ConfigSaved {
        ok_msg: &'static str,
        err_msg: &'static str,
        result: Result<(), String>,
    },

    // Settings tab messages
    OpenLogsFolder,
    ExportLogs,
    #[cfg(windows)]
    LogsExported(Result<bool, ()>),
    RebuildCorruptIdentity,
    IdentityRebuilt(Result<LocalIdentity, String>),

    // About tab messages
}

impl LanoriApp {
    fn new(config: AppConfig, writable: bool) -> (Self, Task<Message>) {
        set_tray_appearance(&config.appearance);
        start_system_tray();

        // Warm up runtime verification in the background so the window shows up right away (˶ᵔ ᵕ ᵔ˶)
        std::thread::spawn(|| {
            easytier::initialize();
        });

        let config_store = ConfigStore::start(APP_PATHS.clone(), writable);
        let (identity, identity_error) = match LocalIdentity::load_or_create(&APP_PATHS) {
            IdentityLoadStatus::Loaded(id) => (Some(*id), None),
            IdentityLoadStatus::Corrupted(err) => (None, Some(err)),
        };

        #[cfg(feature = "ui-acceptance")]
        let capture_script = std::env::var_os("TERRALINK_CAPTURE_DIR").map(|d| CaptureScript {
            dir: PathBuf::from(d),
            step: 0,
            next_capture_at: Instant::now() + Duration::from_millis(1420),
            motion_markers: 0,
            startup_recorded: false,
            join_input: std::env::var_os("TERRALINK_JOIN_INPUT_CAPTURE").is_some(),
            navigation: std::env::var_os("TERRALINK_NAVIGATION_CAPTURE").is_some(),
            navigation_frame: None,
            room_settings: std::env::var_os("TERRALINK_ROOM_SETTINGS_CAPTURE").is_some(),
            room_redesign: std::env::var_os("TERRALINK_ROOM_REDESIGN_CAPTURE").as_deref()
                == Some(std::ffi::OsStr::new("1")),
        });

        #[cfg(feature = "ui-acceptance")]
        let bench_script = std::env::var_os("TERRALINK_BENCH_SCRIPT").map(|_| BenchScript {
            step: 0,
            next_at: Instant::now() + Duration::from_millis(600),
            rapid_remaining: 0,
            phase_frame_count: 0,
        });

        #[cfg(feature = "ui-acceptance")]
        let automated = capture_script.is_some() || bench_script.is_some();

        #[cfg(not(feature = "ui-acceptance"))]
        let automated = false;

        let config = if automated && config.nickname.is_empty() {
            AppConfig { nickname: "玩家".into(), ..config }
        } else {
            config
        };
        let nickname_input = config.nickname.clone();
        let room_name_input = if config.room_default_name.is_empty() {
            let owner = if config.nickname.is_empty() { "我" } else { &config.nickname };
            format!("{owner}的房间")
        } else {
            config.room_default_name.clone()
        };
        let room_max_players = config
            .room_default_max_players
            .clamp(MIN_ROOM_CAPACITY, MAX_ROOM_CAPACITY);

        let onboarding = if !automated && (!config.startup_notice_acknowledged || config.onboarding.choice.is_none()
            || config.nickname.is_empty() || config.onboarding.theme_pending
            || matches!(config.onboarding.guide, GuideStatus::Active(_)))
        {
            Scene::Startup
        } else {
            Scene::Main
        };

        let mut app = Self {
            started_at: Instant::now(),
            intro_started: None,
            intro_pending: true,
            first_dock_started: None,
            startup_keys: Vec::new(),
            onboarding,
            window_minimized: false,
            window_maximized: false,
            last_title_press: None,
            active_tab: NavTab::Play,
            dock_keyboard_focus: None,
            dock_icon_motion: None,
            skins: skin_browser::SkinBrowser::default(),
            log_menu: log_menu::LogMenu::default(),
            logo_motion: None,
            menu_cursor_x: 25.0,
            notification_settings: false,
            settings_changed: None,
            nickname_input,
            nickname_saving: false,
            room_nickname: None,
            nickname_touched: false,
            nickname_error_motion: Default::default(),
            pending_dialog_focus: None,
            theme_preview: None,
            theme_transition: None,
            window_width: 980.0,
            window_height: 650.0,
            window_measure_pending: false,
            backdrop_mode: GlassBackdropMode::SoftwareFrostedFallback,
            dwm_initialized: false,
            backend_logged: false,
            window_id: None,
            window_hidden: false,
            window_focused: true,
            reduced_motion: reduced_motion() || config.appearance.disable_motion,
            dialog: None,
            exit_keyboard_focus: None,
            page_transition: None,
            dock_transition: None,
            room_flash: None,
            last_anim_frame: None,
            total_anim_frames: 0,
            pending_action_start: None,
            config_store,
            config,
            identity,
            identity_error,
            room_snap: RoomStatusSnapshot::default(),
            room_members: Default::default(),
            room_poll_in_flight: false,
            roster_refresh_pending: false,
            close_room_id: None,
            close_room_pending: false,
            host_close: None,
            closing_view_at: None,
            closing_indicator_visible: false,
            invite_copied_at: None,
            release: Default::default(),
            kick_prompt: None,
            room_settings: None,
            play_transition: None,
            room_flow_change: None,
            room_panel_size: Default::default(),
            room_flow_error: None,
            departing_room: None,
            room_name_input,
            create_error_motion: Default::default(),
            dice: None,
            exit_room: None,
            room_start_pending: false,
            exit_pending: false,
            exit_save_error: None,
            room_max_players: if room_max_players == 0 {
                DEFAULT_ROOM_CAPACITY
            } else {
                room_max_players
            },
            join_input: Default::default(),
            join_generation: 0,
            join_attempt: None,
            cancelled_join_attempt: None,
            relay_prompted_session: None,
            relay_auto_session: None,
            relay_saving: None,
            relay_busy: false,
            cached_relay_rate_mib_s: relay_budget::INITIAL_RATE,
            relay_sample: None,
            relay_recovery_since: None,
            relay_sample_in_flight: false,
            last_exception_notified: None,
            relay_modal: None,
            toasts: ToastQueue::default(),
            #[cfg(feature = "ui-acceptance")]
            capture_script,
            #[cfg(feature = "ui-acceptance")]
            bench_script,
            network_adapters: Vec::new(),
            port_map_status_text: "已关闭".into(),
            egress_status_text: "自动".into(),
            _network_watcher: None,
        };

        if app.config.port_mapping_authorized {
            app.port_map_status_text = "已授权".into();
        }
        crate::net::set_port_map_authorization(app.config.port_mapping_authorized);
        let init_egress_policy = crate::net::egress::EgressPolicy::Auto;
        let init_gen = crate::net::begin_egress_policy_update(init_egress_policy.clone());
        if !automated {
            app._network_watcher = Some(crate::net::watcher::DesktopNetworkWatcher::start(
                std::sync::Arc::new(move |epoch| {
                    let (generation, status) = crate::net::on_os_network_changed_versioned(epoch);
                    if let crate::net::EgressApplyStatus::Applied(sel) = status {
                        let _ = crate::net::apply_egress_rpc_if_current(
                            generation,
                            sel.bind_interface_arg.as_deref(),
                            controller::apply_egress_policy_live,
                        );
                    }
                }),
            ));
        }
        let net_init_task = Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let _ = crate::net::evaluate_egress_policy_for_generation(
                        init_gen,
                        init_egress_policy,
                    );
                    let snap = crate::net::snapshot();
                    (
                        snap.adapters.clone(),
                        snap.port_map_status_label(),
                        snap.egress_status_label(),
                    )
                })
                .await
                .unwrap_or_else(|_| (Vec::new(), "已关闭".to_string(), "自动".to_string()))
            },
            |(adapters, pm_label, egress_label)| {
                Message::NetworkAdaptersLoaded(adapters, pm_label, egress_label)
            },
        );

        if !writable {
            app.toasts.push("配置迁移未完成，本次设置仅在内存中生效", ToastKind::Warning, None);
        }

        if let Some(ref err) = app.identity_error {
            let msg = if err == "身份保存失败" {
                "身份保存失败"
            } else {
                "本机身份文件异常 请在设置中检查"
            };
            app.toasts.push(msg, ToastKind::Error, None);
        }

        let relay_rate_task = Task::perform(
            async {
                tokio::task::spawn_blocking(|| easytier::get_relay_preferences().rate_limit_mib_s)
                    .await
                    .unwrap_or(4.0)
            },
            Message::RelayRateLoaded,
        );

        (
            app,
            Task::batch([
                relay_rate_task,
                net_init_task,
                if automated { Task::none() } else { Task::done(Message::Release(release::Event::Start)) },
                window::get_latest().map(Message::WindowLocated),
            ]),
        )
    }

    pub(super) fn motion_enabled(&self) -> bool {
        !self.reduced_motion
            && !self.window_hidden
            && !self.window_minimized
    }

    fn startup_locked(&self) -> bool {
        !self.reduced_motion && (self.intro_pending || self.intro_started.is_some())
    }

    fn startup_progress(&self, now: Instant) -> Option<f32> {
        if self.reduced_motion {
            return None;
        }
        self.intro_started.map(|start| motion::progress(start, now, INTRO_DURATION))
            .or_else(|| self.intro_pending.then_some(0.0))
    }

    fn config_for_save(&self) -> AppConfig {
        let mut config = self.config.clone();
        // Carry the pending nickname through coalesced writes so a fresh rename is not overwritten
        if self.nickname_saving {
            config.nickname.clone_from(&self.nickname_input);
        }
        if let Some(enabled) = self.relay_saving {
            config.relay_onboarding_done = true;
            config.relay_preference_enabled = enabled;
        }
        config
    }

    fn persist_config(&self) {
        self.config_store.schedule_debounced(self.config_for_save());
    }

    fn room_entry_allowed(&self) -> bool {
        !self.release.installing && !self.startup_locked() && !self.onboarding.blocks_main()
            && !self.config.nickname.is_empty() && !self.nickname_saving
            && !self.exit_pending && self.exit_save_error.is_none() && !self.close_room_pending
            && self.join_attempt.is_none()
    }

    fn effective_theme(&self) -> appearance::ThemePreset {
        let preview = self.theme_preview.filter(|_| {
            self.dialog
                .as_ref()
                .is_some_and(|dialog| dialog.kind == DialogKind::ThemeSelection && !dialog.is_closing())
        });
        preview.unwrap_or(self.config.appearance.theme)
    }

    fn sync_system_theme_icon(&self) {
        let mut appearance = self.config.appearance.clone();
        appearance.theme = self.effective_theme();
        set_tray_appearance(&appearance);
    }

    pub(super) fn visual(&self) -> appearance::Visual {
        let visual = self.effective_theme().visual();
        if let Some((started, from)) = self.theme_transition {
            let t = motion::ease_out(motion::progress(
                started,
                Instant::now(),
                Duration::from_millis(240),
            ));
            from.blend(visual, t)
        } else {
            visual
        }
    }

    fn is_animating(&self) -> bool {
        self.onboarding.animating(
            Instant::now(),
            self.motion_enabled() && self.dialog.is_none(),
        )
            || (self.motion_enabled()
                && (self.intro_pending || self.intro_started.is_some() || self.first_dock_started.is_some()))
            || (self.dialog.as_ref().is_some_and(|d| d.kind == DialogKind::Join) && self.join_input.animating())
            || self.theme_transition.is_some()
            || self.release.moving()
            || (self.active_tab == NavTab::About && self.motion_enabled() && self.release.checking())
            || (self.notice_visible() && self.release.notice_needs_frame())
            || self.log_menu.moving()
            || self.logo_motion.is_some()
            || self.settings_changed.is_some()
            || (self.active_tab == NavTab::Skins && self.motion_enabled() && self.skins.transitioning())
            || self.page_transition.is_some()
            || self.dock_transition.is_some()
            || self.dock_icon_motion.is_some()
            || self.room_flash.is_some()
            || (self.active_tab == NavTab::Play && self.motion_enabled() && (self.room_start_pending || matches!(self.room_snap.state_name.as_str(),
                "host-scanning" | "host-starting" | "guest-connecting" | "guest-starting")))
            || (self.active_tab == NavTab::Play && self.motion_enabled() && self.closing_view_at.is_some()
                && self.host_close.as_ref().is_none_or(|close| close.error.is_none()))
            || (self.motion_enabled()
                && (self.create_error_motion.is_animating() || self.nickname_error_motion.is_animating()))
            || self.dice.is_some_and(|(start, _)| start.elapsed() < Duration::from_millis(380))
            || self.play_transition.is_some()
            || self.room_flow_change.is_some()
            || self.invite_copied_at.is_some()
            || (self.active_tab == NavTab::Play && self.room_members.animating())
            || self.pending_dialog_focus.is_some()
            || self.dialog.as_ref().is_some_and(Dialog::is_animating)
            || self.toasts.is_animating()
    }

    fn needs_maintenance_timer(&self) -> bool {
        let announcement_open = self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::Announcement);
        if self.release.tick_needed(announcement_open)
            || (self.closing_view_at.is_some() && !self.closing_indicator_visible)
        {
            return true;
        }
        !self.dwm_initialized
            || !self.backend_logged
            || (!self.window_hidden
                && (!self.toasts.is_empty()
                    || self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::Relay && !dialog.is_closing())
                        && self.relay_modal.as_ref().is_some_and(|relay| !relay.is_ready())))
    }

    fn automation_active(&self) -> bool {
        #[cfg(feature = "ui-acceptance")]
        return self.capture_script.is_some() || self.bench_script.is_some();
        #[cfg(not(feature = "ui-acceptance"))]
        false
    }

    fn page_height(&self) -> f32 {
        self.window_height - crate::platform::window_frame::TITLE_TOP_INSET
            - crate::platform::window_frame::CONTROL_DOCK_HEIGHT
            - 2.0 * MAIN_ROW_GAP - DOCK_TOP_PADDING - dock::DOCK_HEIGHT - MAIN_BOTTOM_PADDING
    }

    fn room_poll_interval(&self) -> Option<Duration> {
        if self.automation_active() {
            return None;
        }
        let active_room = self.room_snap.state_name != "waiting" || self.join_attempt.is_some();
        if self.host_close.as_ref().is_some_and(|close| close.error.is_none())
            || self.room_snap.state_name == "host-closing"
        {
            Some(Duration::from_millis(160))
        } else if active_room {
            Some(Duration::from_secs(1))
        } else if self.window_hidden {
            // Take a nap when hidden in tray and not in a room, no background polling (˘ω˘)
            None
        } else {
            Some(Duration::from_secs(3))
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subs = Vec::with_capacity(6);

        // Follow VSync only while visible and animating, drop to 0 Hz when idle or hidden
        if !self.window_hidden && !self.window_minimized && self.is_animating() {
            subs.push(window::frames().map(Message::AnimationFrame));
        }

        // Wake on tray channel events instead of polling
        subs.push(Subscription::run(tray_event_stream));
        subs.push(Subscription::run(roster_event_stream));

        // Run the low-frequency tick only while DWM init, toasts, or the 5s countdown are active
        if self.needs_maintenance_timer() {
            subs.push(
                iced::time::every(Duration::from_millis(200)).map(|_| Message::TimerMaintenance),
            );
        }

        // Non-overlapping room status poll, pauses automatically when hidden outside a room
        if let Some(interval) = self.room_poll_interval() {
            subs.push(iced::time::every(interval).map(|_| Message::PollRoomTick));
        }

        if self.config.relay_preference_enabled && self.room_snap.relay_allow {
            subs.push(
                iced::time::every(Duration::from_secs(8)).map(|_| Message::SampleRelayBudget),
            );
        }
        // Opt-in screenshot or frame-time benchmark driver
        #[cfg(feature = "ui-acceptance")]
        if self.capture_script.is_some() || self.bench_script.is_some() {
            subs.push(
                iced::time::every(Duration::from_millis(16)).map(|_| Message::AutomationTick),
            );
        }

        // Window lifecycle and keyboard shortcuts
        subs.push(iced::event::listen_with(|event, _status, id| match event {
            Event::Window(window::Event::CloseRequested)
            | Event::Window(window::Event::Opened { .. })
            | Event::Window(window::Event::Resized(_))
            | Event::Window(window::Event::Moved(_))
            | Event::Window(window::Event::Focused)
            | Event::Window(window::Event::Unfocused)
            | Event::Keyboard(keyboard::Event::KeyPressed { .. } | keyboard::Event::KeyReleased { .. }) => {
                Some(Message::WindowEvent(id, event))
            }
            _ => None,
        }));

        Subscription::batch(subs)
    }

    fn update_window_size(&mut self, size: iced::Size) {
        if (self.window_width, self.window_height) == (size.width, size.height)
            || size.width <= 0.0 || size.height <= 0.0
        {
            return;
        }
        self.window_width = size.width;
        self.window_height = size.height;
        if matches!(self.room_snap.state_name.as_str(), "host-ok" | "guest-ok") {
            self.room_members.sync(self.room_snap.state_generation, self.room_snap.roster.as_ref(),
                size.width, Instant::now(), self.motion_enabled());
        }
        if let Scene::Guide(guide) = &mut self.onboarding {
            guide.invalidate(Instant::now());
        }
    }

    fn log_render_backend_once(&mut self) {
        if self.backend_logged {
            return;
        }
        let status = detect_render_backend();
        // Wait 150ms for WGPU's first surface init before reporting a Tiny-Skia fallback
        if !status.is_hardware_gpu() && self.started_at.elapsed() < Duration::from_millis(180) {
            return;
        }
        self.backend_logged = true;
        let summary = status.summary();
        if status.is_hardware_gpu() {
            crate::logging!("app", "Render backend: WGPU hardware");
        } else {
            crate::logging!("app", "Render backend: software");
        }
        record_event(
            "render_backend",
            json!({
                "summary": summary,
                "is_hardware_gpu": status.is_hardware_gpu(),
                "dwm_mode": format!("{:?}", self.backdrop_mode),
                "rss_mb": (current_rss_mb() * 100.0).round() / 100.0,
            }),
        );
    }

    fn enter_lobby(&mut self, now: Instant) -> Task<Message> {
        self.active_tab = NavTab::Play;
        self.onboarding = Scene::Main;
        if self.config.onboarding.theme_pending {
            return self.open_dialog(DialogKind::ThemeSelection);
        }
        if self.motion_enabled() {
            self.first_dock_started = Some(now);
            record_startup_phase("first_dock_start");
        }
        if self.config.nickname.is_empty() {
            self.open_dialog(DialogKind::Nickname)
        } else {
            Task::none()
        }
    }

    fn advance_onboarding(&mut self, now: Instant) -> Task<Message> {
        match &mut self.onboarding {
            Scene::Startup if !self.intro_pending && self.intro_started.is_none() => {
                if !self.config.startup_notice_acknowledged {
                    return self.open_dialog(DialogKind::StartupNotice);
                }
                match self.config.onboarding.guide {
                    GuideStatus::Active(target) => self.begin_guide(Some(target), now),
                    _ if self.config.onboarding.choice.is_some() => {
                        if self.config.nickname.is_empty() || self.config.onboarding.theme_pending {
                            return self.enter_lobby(now);
                        }
                        self.onboarding = Scene::Main;
                    }
                    _ => {
                        let animate = self.motion_enabled();
                        self.onboarding = Scene::Welcome(Welcome::new(now, animate));
                        record_startup_phase(if animate { "welcome_start" } else { "welcome_ready" });
                    }
                }
            }
            Scene::Welcome(welcome) => {
                let was_entering = welcome.entering();
                let choice = welcome.advance(now);
                if was_entering && !welcome.entering() {
                    record_startup_phase("welcome_ready");
                }
                if let Some(choice) = choice {
                    match choice {
                        Experience::New => self.begin_guide(None, now),
                        Experience::Returning => return self.enter_lobby(now),
                    }
                }
            }
            Scene::Guide(guide) => match guide.advance(now, iced::Size::new(self.window_width, self.window_height)) {
                GuideTick::Pending => {}
                GuideTick::Ended => return self.enter_lobby(now),
                GuideTick::Missing(target) => {
                    crate::logging!("UI", "Guide target unavailable: {:?}", target);
                    if guide.go(true, now) {
                        self.active_tab = guide.page();
                        self.config.onboarding.guide = GuideStatus::Active(guide.target());
                    } else {
                        self.config.onboarding.guide = GuideStatus::Paused(target);
                        self.persist_config();
                        return self.enter_lobby(now);
                    }
                    self.persist_config();
                }
            },
            _ => {}
        }
        Task::none()
    }

    fn begin_guide(&mut self, target: Option<Target>, now: Instant) {
        let guide = Guide::start(target, now, self.motion_enabled());
        self.active_tab = guide.page();
        self.page_transition = None;
        self.dock_transition = None;
        self.play_transition = None;
        self.departing_room = None;
        self.dock_keyboard_focus = None;
        self.onboarding = Scene::Guide(guide);
    }

    fn guide_step(&mut self, forward: bool, now: Instant) {
        let Scene::Guide(guide) = &mut self.onboarding else { return };
        if self.dialog.is_some() || !guide.can_navigate() { return; }
        if forward && guide.is_last() {
            guide.close(now, true, iced::Size::new(self.window_width, self.window_height));
            self.config.onboarding.guide = GuideStatus::Complete;
        } else if guide.go(forward, now) {
            if self.active_tab != guide.page() {
                self.active_tab = guide.page();
                guide.invalidate(now);
            }
            self.config.onboarding.guide = GuideStatus::Active(guide.target());
        } else {
            return;
        }
        self.persist_config();
    }

    fn onboarding_key(&mut self, key: iced::keyboard::Key<&str>, shift: bool) -> Task<Message> {
        use iced::keyboard::{Key::Named, key::Named as K};
        match &mut self.onboarding {
            Scene::Welcome(welcome) if welcome.can_choose() => match key {
                Named(K::Tab) => welcome.next_focus(shift),
                Named(K::ArrowLeft) => welcome.focus = Some(Experience::New),
                Named(K::ArrowRight) => welcome.focus = Some(Experience::Returning),
                Named(K::Enter | K::Space) => {
                    if let Some(choice) = welcome.focus {
                        return self.handle_message(Message::WelcomeChoose(choice));
                    }
                }
                _ => {}
            },
            Scene::Guide(guide) if !guide.is_closing() => match key {
                Named(K::Escape) => {
                    self.config.onboarding.guide = GuideStatus::Paused(guide.target());
                    guide.close(Instant::now(), false, iced::Size::new(self.window_width, self.window_height));
                    self.persist_config();
                }
                Named(K::Tab) => guide.toggle_focus(),
                Named(K::ArrowLeft) => self.guide_step(false, Instant::now()),
                Named(K::ArrowRight) => self.guide_step(true, Instant::now()),
                Named(K::Enter | K::Space) => {
                    let forward = !guide.focus_back;
                    self.guide_step(forward, Instant::now());
                }
                _ => {}
            },
            _ => {}
        }
        Task::none()
    }

    fn notice_visible(&self) -> bool {
        self.window_id.is_some() && self.window_focused && !self.window_hidden && !self.window_minimized
            && self.dialog.as_ref().is_some_and(|dialog| {
                dialog.kind == DialogKind::Announcement && matches!(dialog.phase, dialog::Phase::Open)
            })
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        let handler_t0 = perf_enabled().then(Instant::now);
        let previous = self.play_stage();
        let mut previous_flow = self.room_flow();
        let closing_form = self.dialog.as_ref()
            .filter(|dialog| dialogs::room_form(dialog.kind) && dialog.is_closing())
            .map(|dialog| dialog.kind);
        let notice_frame = matches!(&message, Message::AnimationFrame(_)) && self.notice_visible();
        if let Message::AnimationFrame(now) = &message
            && self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::Announcement)
        {
            self.release.record_notice_first_frame(*now);
        }
        let task = self.handle_message(message);
        let task = if !self.room_poll_in_flight && std::mem::take(&mut self.roster_refresh_pending) {
            Task::batch([task, self.trigger_immediate_room_poll()])
        } else {
            task
        };
        let now = Instant::now();
        self.closing_indicator_visible = self.closing_view_at
            .is_some_and(|start| now.saturating_duration_since(start) >= Duration::from_millis(180));
        self.release.update_notice_visibility(self.notice_visible(), notice_frame, now);
        self.update_play_transition(previous, now);
        if closing_form.is_some_and(|kind| self.dialog.as_ref().is_none_or(|dialog| dialog.kind != kind || !dialog.is_closing())) {
            previous_flow = None;
            self.room_flow_change = None;
            self.room_panel_size.set(Default::default());
        }
        self.update_room_flow(previous_flow, now);
        if let Some(t0) = handler_t0 {
            let us = t0.elapsed().as_micros();
            if us >= 1000 {
                record_event("slow_update_us", json!({ "us": us }));
            }
        }
        Task::batch([task, self.present_release()])
    }

    fn handle_message(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::AnimationFrame(now) => {
                self.log_menu.advance(now);
                if self.logo_motion.is_some_and(|(start, _)| now.saturating_duration_since(start) >= logo::DURATION) {
                    self.logo_motion = None;
                }
                self.release.advance(now);
                self.create_error_motion.advance(now);
                self.nickname_error_motion.advance(now);
                if self.settings_changed.as_ref().is_some_and(|transition| transition.finished(now)) {
                    self.settings_changed = None;
                }
                self.skins.advance(now);
                if self.invite_copied_at.is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_millis(900)) {
                    self.invite_copied_at = None;
                }
                if self.room_flow_change.as_ref().is_some_and(|transition| transition.finished(now)) {
                    self.room_flow_change = None;
                    if self.room_flow().is_none() {
                        self.room_panel_size.set(Default::default());
                    }
                }
                if self.play_transition.as_ref().is_some_and(|transition| transition.finished(now)) {
                    self.play_transition = None;
                    self.departing_room = None;
                }
                if self.theme_transition.is_some_and(|(start, _)| {
                    now.saturating_duration_since(start) >= Duration::from_millis(240)
                }) {
                    self.theme_transition = None;
                }
                if self.intro_pending {
                    self.intro_pending = false;
                    if self.motion_enabled() {
                        self.intro_started = Some(Instant::now());
                        record_startup_phase("intro_start");
                    } else {
                        record_startup_phase("intro_ready");
                    }
                }
                if self
                    .intro_started
                    .is_some_and(|started| now.saturating_duration_since(started) >= INTRO_DURATION)
                {
                    self.intro_started = None;
                    record_startup_phase("intro_ready");
                }
                if self.first_dock_started.is_some_and(|started| {
                    now.saturating_duration_since(started) >= FIRST_DOCK_DURATION
                }) {
                    self.first_dock_started = None;
                    record_startup_phase("first_dock_ready");
                }
                let onboarding_task = if self.dialog.is_none() && !self.exit_pending && self.exit_save_error.is_none() {
                    self.advance_onboarding(now)
                } else {
                    Task::none()
                };
                self.join_input.advance(now);
                self.room_members.advance(now);
                self.total_anim_frames = self.total_anim_frames.saturating_add(1);
                #[cfg(feature = "ui-acceptance")]
                if let Some(bench) = &mut self.bench_script {
                    bench.phase_frame_count = bench.phase_frame_count.saturating_add(1);
                }
                if let Some((action, started)) = self.pending_action_start.take() {
                    record_event(
                        "action_first_frame",
                        json!({
                            "action": action,
                            "latency_ms": (started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
                        }),
                    );
                }
                if perf_enabled() {
                    if let Some(prev) = self.last_anim_frame {
                        let dt_ms = now.saturating_duration_since(prev).as_secs_f64() * 1000.0;
                        // Ignore gaps over 250ms between separate animations in frame-interval stats
                        if dt_ms <= 250.0 {
                            record_event(
                                "frame_dt",
                                json!({
                                    "dt_ms": (dt_ms * 1000.0).round() / 1000.0,
                                    "dialog": self.dialog.as_ref().map(|d| format!("{:?}", d.kind)),
                                    "dock_anim": self.dock_transition.is_some(),
                                }),
                            );
                        }
                    }
                    self.last_anim_frame = Some(now);
                }
                self.log_render_backend_once();
                self.toasts.tick();

                #[cfg(feature = "ui-acceptance")]
                let motion_frame = self.record_dialog_frame(now);
                #[cfg(not(feature = "ui-acceptance"))]
                let motion_frame = Task::none();

                if self.room_flash.is_some_and(|(start, _)| {
                    now.saturating_duration_since(start) >= ROOM_FEEDBACK_DURATION
                }) {
                    self.room_flash = None;
                }
                let frame = self.navigation_time(now);
                if self.dock_icon_motion.is_some_and(|animation| {
                    frame.saturating_duration_since(animation.started) >= dock::ICON_DURATION
                }) {
                    self.dock_icon_motion = None;
                }
                if self.page_transition.as_ref().is_some_and(|(start, _, _)| {
                    frame.saturating_duration_since(*start) >= PAGE_DURATION
                }) {
                    self.page_transition = None;
                }
                if self.dock_transition.is_some_and(|(start, _, _)| {
                    frame.saturating_duration_since(start).as_millis() >= 210
                }) {
                    self.dock_transition = None;
                }
                let focus_task = self
                    .pending_dialog_focus
                    .take()
                    .filter(|&kind| {
                        self.dialog
                            .as_ref()
                            .is_some_and(|dialog| dialog.kind == kind && !dialog.is_closing())
                    })
                    .map(focus_dialog_input)
                    .unwrap_or_else(Task::none);
                if let Some(dialog) = &mut self.dialog {
                    if let Some(after) = dialog.tick(now, self.reduced_motion) {
                        self.last_anim_frame = None;
                        return Task::batch([motion_frame, focus_task, self.finish_closed_dialog(after)]);
                    }
                }
                if !self.is_animating() {
                    self.last_anim_frame = None;
                }
                Task::batch([motion_frame, focus_task, onboarding_task])
            }

            Message::WelcomeChoose(choice) => {
                let now = Instant::now();
                if self.dialog.is_none() && !self.exit_pending && !self.startup_locked()
                    && let Scene::Welcome(welcome) = &mut self.onboarding
                    && welcome.choose(choice, now)
                {
                    self.config.onboarding.choice = Some(choice);
                    self.config.onboarding.theme_pending = true;
                    self.config.onboarding.guide = match choice {
                        Experience::New => GuideStatus::Active(onboarding::first_target()),
                        Experience::Returning => GuideStatus::NotStarted,
                    };
                    self.persist_config();
                    if !self.motion_enabled() {
                        return self.advance_onboarding(now);
                    }
                }
                Task::none()
            }
            Message::GuideStep(forward) => {
                self.guide_step(forward, Instant::now());
                Task::none()
            }

            Message::TimerMaintenance => {
                self.toasts.tick();
                if !self.dwm_initialized && self.started_at.elapsed() >= Duration::from_millis(120)
                {
                    self.dwm_initialized = true;
                    bind_main_window();
                    self.backdrop_mode = apply_window_backdrop();
                }
                self.log_render_backend_once();
                self.release_maintenance(Instant::now())
            }

            Message::Tray(action) => match action {
                TrayAction::Restore => {
                    if let Some(id) = self.window_id {
                        self.window_hidden = false;
                        window::change_mode(id, window::Mode::Windowed)
                            .chain(window::minimize(id, false))
                            .chain(window::gain_focus(id))
                    } else {
                        Task::none()
                    }
                }
                TrayAction::Exit => self.exit_program(),
            },

            Message::PollRoomTick => self.trigger_immediate_room_poll(),
            Message::RosterChanged => {
                self.roster_refresh_pending = self.room_poll_in_flight;
                self.trigger_immediate_room_poll()
            }

            #[cfg(feature = "ui-acceptance")]
            Message::AutomationTick => {
                if let Some(task) = self.drive_capture_script() {
                    return task;
                }
                if let Some(task) = self.drive_bench_script() {
                    return task;
                }
                Task::none()
            }

            Message::WindowLocated(id) => {
                self.window_id = id;
                bind_main_window();
                #[cfg(windows)]
                if id.is_some() {
                    return Task::perform(async {
                        tokio::time::sleep(Duration::from_millis(1000)).await;
                        tokio::task::spawn_blocking(|| {
                            let result = crate::release_channel::install::confirm_running_version();
                            let error = crate::release_channel::install::take_install_error();
                            match result { Ok(version) => (version, error), Err(why) => (None, Some(why)) }
                        }).await.unwrap_or_default()
                    }, |(version, error)| Message::Release(release::Event::Health(version, error)));
                }
                Task::none()
            }

            Message::RelayRateLoaded(rate) => {
                self.cached_relay_rate_mib_s = rate;
                Task::none()
            }

            Message::DismissRoomFlowError => {
                self.room_flow_error = None;
                Task::none()
            }
            Message::DialogChoice(after) => {
                let notice_visible = self.notice_visible();
                if let Some(dialog) = &self.dialog {
                    let allowed = match after {
                        DialogAfter::Dismiss => !(dialog.kind == DialogKind::Kick
                            && self.kick_prompt.as_ref().is_some_and(|prompt| prompt.pending)) && !matches!(dialog.kind, DialogKind::ExitSave | DialogKind::SkinNotice | DialogKind::StartupNotice | DialogKind::Nickname | DialogKind::ThemeSelection | DialogKind::Announcement | DialogKind::RoomEnded),
                        DialogAfter::ReadAnnouncement => dialog.kind == DialogKind::Announcement
                            && notice_visible && self.release.notice_ready(Instant::now()),
                        DialogAfter::DisableReleaseFeed(kind) => dialog.kind == DialogKind::DisableReleaseFeed(kind),
                        DialogAfter::DownloadRelease | DialogAfter::DismissRelease => dialog.kind == DialogKind::ReleaseUpdate,
                        DialogAfter::AcknowledgeStartupNotice => dialog.kind == DialogKind::StartupNotice,
                        DialogAfter::NicknameReady => dialog.kind == DialogKind::Nickname
                            && !self.nickname_saving && !self.config.nickname.is_empty(),
                        DialogAfter::ThemeReady => dialog.kind == DialogKind::ThemeSelection
                            && !self.config.onboarding.theme_pending,
                        DialogAfter::AcknowledgeSkinNotice => dialog.kind == DialogKind::SkinNotice,
                        DialogAfter::Create => dialog.kind == DialogKind::Create && room_name_error(&self.room_name_input).is_none(),
                        DialogAfter::SaveRoomSettings => dialog.kind == DialogKind::RoomSettings,
                        DialogAfter::RelayPrompt => false,
                        DialogAfter::Relay(allow) => dialog.kind == DialogKind::Relay
                            && self.relay_modal.as_ref().is_some_and(|relay| !allow || relay.is_ready()),
                        DialogAfter::Open(_) => false,
                        DialogAfter::PortMap(_) => dialog.kind == DialogKind::PortMap,
                        DialogAfter::Exit => dialog.kind == DialogKind::Close,
                        DialogAfter::RetryExit | DialogAfter::DiscardExit => dialog.kind == DialogKind::ExitSave,
                        DialogAfter::CloseRoom => dialog.kind == DialogKind::CloseRoom,
                        DialogAfter::ReturnToLobby => dialog.kind == DialogKind::RoomEnded,
                        DialogAfter::LeaveRoom(index) => dialog.kind == DialogKind::LeaveRoom(index),
                    };
                    if allowed && !dialog.is_closing() {
                        if after == DialogAfter::SaveRoomSettings {
                            return self.save_room_settings();
                        }
                        if dialog.kind == DialogKind::Join && self.join_attempt.is_some() {
                            return self.cancel_join();
                        }
                        if after == DialogAfter::Relay(false) {
                            let room = self.relay_modal.as_ref().and_then(|relay| relay.room.clone());
                            let save = self.save_relay_choice(room, false);
                            let after = self.relay_return();
                            return Task::batch([save, self.close_dialog(after)]);
                        }
                        let after = if dialog.kind == DialogKind::Relay && after == DialogAfter::Dismiss {
                            self.relay_return()
                        } else { after };
                        return self.close_dialog(after);
                    }
                }
                Task::none()
            }

            Message::OpenKick { room_id, member_id } => self.open_kick(room_id, member_id),
            Message::ConfirmKick => self.confirm_kick(),
            Message::MemberActionDone { room, member, result } => {
                if let Some(prompt) = self.kick_prompt.as_mut()
                    .filter(|prompt| prompt.room_id == room && prompt.member_id == member)
                {
                    prompt.pending = false;
                    prompt.error = result.err();
                    if result.is_ok() && self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::Kick) {
                        let dismiss = self.handle_message(Message::DialogChoice(DialogAfter::Dismiss));
                        return Task::batch([dismiss, self.trigger_immediate_room_poll()]);
                    }
                }
                self.trigger_immediate_room_poll()
            }

            Message::HostScanStarted(snapshot) => {
                let task = self.handle_message(Message::PollRoomResult(snapshot));
                self.room_start_pending = false;
                task
            }
            Message::JoinRoomStarted(generation, controller_id) => {
                if generation != self.join_generation {
                    return Task::none();
                }
                self.room_start_pending = false;
                let Some(attempt) = &mut self.join_attempt else {
                    return Task::none();
                };
                attempt.controller_id = controller_id;
                if attempt.cancelling {
                    return match controller_id {
                        Some(id) => self.cancel_join_request(id),
                        None => self.finish_cancelled_join(),
                    };
                }
                if controller_id.is_none() {
                    self.join_attempt = None;
                    if self.join_editor_open() {
                        self.join_input.error = Some(JoinError::Other("当前正在联机中"));
                    } else {
                        self.toasts.push("当前正在联机中", ToastKind::Warning, None);
                    }
                }
                self.trigger_immediate_room_poll()
            }

            Message::JoinCancelFinished(generation) => {
                if generation == self.join_generation && self.join_attempt.is_some_and(|attempt| attempt.cancelling) {
                    self.finish_cancelled_join()
                } else {
                    Task::none()
                }
            }

            Message::WindowMeasured(size) => {
                self.window_measure_pending = false;
                self.update_window_size(size);
                Task::none()
            }

            Message::WindowEvent(id, ev) => {
                self.window_id = Some(id);
                let startup_keys_locked = self.dialog.is_none()
                    && (self.startup_locked()
                        || self.first_dock_started.is_some()
                        || matches!(&self.onboarding, Scene::Welcome(welcome) if welcome.entering()));
                if startup_key_blocked(&mut self.startup_keys, &ev, startup_keys_locked) {
                    return Task::none();
                }
                if self.dialog.is_none() && self.onboarding.blocks_main()
                    && let Event::Keyboard(iced::keyboard::Event::KeyPressed { key, modifiers, .. }) = &ev
                {
                    return self.onboarding_key(key.as_ref(), modifiers.shift());
                }
                match ev {
                    Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                        self.menu_cursor_x = position.x;
                        Task::none()
                    }
                    Event::Window(window::Event::Unfocused) => {
                        self.dismiss_setting_menu();
                        self.window_focused = false;
                        self.skins.pause_preview();
                        self.toasts.interact(ToastMessage::Collapse, self.motion_enabled());
                        Task::none()
                    }
                    Event::Keyboard(keyboard::Event::KeyPressed { key, .. })
                        if self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::SkinNotice)
                            && matches!(key.as_ref(), Key::Named(Named::Enter | Named::Space)) =>
                    {
                        self.handle_message(Message::DialogChoice(DialogAfter::AcknowledgeSkinNotice))
                    }
                    Event::Window(window::Event::Resized(size) | window::Event::Opened { size, .. }) => {
                        self.update_window_size(size);
                        self.window_maximized = crate::platform::window_frame::maximized();
                        if perf_enabled() {
                            record_event(
                                "window_resized",
                                json!({ "w": size.width, "h": size.height }),
                            );
                        }
                        Task::none()
                    }
                    Event::Window(window::Event::Moved(point)) => {
                        if perf_enabled() {
                            record_event("window_moved", json!({ "x": point.x, "y": point.y }));
                        }
                        if self.window_measure_pending {
                            Task::none()
                        } else {
                            self.window_measure_pending = true;
                            window::get_size(id).map(Message::WindowMeasured)
                        }
                    }
                    Event::Window(window::Event::Focused) => {
                        self.window_focused = true;
                        self.skins.pause_preview();
                        let restoring = self.window_minimized || self.window_hidden;
                        self.window_minimized = false;
                        self.window_hidden = false;
                        if restoring {
                            refresh_window_theme_icon();
                        }
                        if restoring && self.active_tab == NavTab::Skins && self.config.skin_notice_acknowledged
                            && !self.onboarding.blocks_main() && !self.exit_pending
                        {
                            return self.handle_message(Message::Skin(skin_browser::SkinMessage::Enter));
                        }
                        Task::none()
                    }
                    Event::Window(window::Event::CloseRequested) => {
                        self.handle_message(Message::CloseWindow)
                    }
                    Event::Keyboard(iced::keyboard::Event::KeyPressed { key, modifiers, .. })
                        if self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::Close)
                            && matches!(key.as_ref(), iced::keyboard::Key::Named(
                                iced::keyboard::key::Named::Tab | iced::keyboard::key::Named::Enter | iced::keyboard::key::Named::Space
                            )) =>
                    {
                        if key.as_ref() == iced::keyboard::Key::Named(iced::keyboard::key::Named::Tab) {
                            self.exit_keyboard_focus = Some(self.exit_keyboard_focus.map_or(modifiers.shift(), |focused| !focused));
                            Task::none()
                        } else if let Some(confirm) = self.exit_keyboard_focus {
                            self.handle_message(Message::DialogChoice(if confirm { DialogAfter::Exit } else { DialogAfter::Dismiss }))
                        } else {
                            Task::none()
                        }
                    }
                    Event::Keyboard(iced::keyboard::Event::KeyPressed { key, modifiers, .. })
                        if self.dialog.is_none() && modifiers.control() =>
                    {
                        let tab = match key.as_ref() {
                            iced::keyboard::Key::Character("1") => NavTab::Play,
                            iced::keyboard::Key::Character("2") => NavTab::Skins,
                            iced::keyboard::Key::Character("3") => NavTab::Settings,
                            iced::keyboard::Key::Character("4") => NavTab::About,
                            _ => return Task::none(),
                        };
                        self.handle_message(Message::SelectTabByKey(tab))
                    }
                    Event::Keyboard(iced::keyboard::Event::KeyPressed { key, .. })
                        if key
                            == iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape)
                            && !skin_browser::ime_composing() =>
                    {
                        if self.log_menu.visible() {
                            self.handle_message(Message::CloseLogMenu)
                        } else if self.dialog.as_ref().is_some_and(|d| d.kind == DialogKind::ReleaseUpdate) {
                            self.handle_message(Message::DialogChoice(DialogAfter::DismissRelease))
                        } else if self.dialog.is_some() {
                            self.handle_message(Message::DialogChoice(DialogAfter::Dismiss))
                        } else if self.active_tab == NavTab::Skins && self.skins.detail_open() {
                            self.handle_message(Message::Skin(skin_browser::SkinMessage::Back))
                        } else {
                            Task::none()
                        }
                    }
                    Event::Keyboard(iced::keyboard::Event::KeyPressed { key, modifiers, .. })
                        if self.join_editor_open() && modifiers.control()
                            && matches!(key.as_ref(), iced::keyboard::Key::Character("v" | "V")) =>
                    {
                        // Iced's clipboard read is flaky on Windows, route invite copy/paste through `clipboard-win`
                        #[cfg(windows)]
                        {
                            let text = clipboard_win::get_clipboard_string().unwrap_or_default();
                            self.handle_message(Message::JoinPaste(text))
                        }
                        #[cfg(not(windows))]
                        {
                            let generation = self.join_generation;
                            Task::perform(iced::clipboard::read(), move |text| {
                                Message::JoinClipboardRead(generation, text.unwrap_or_default())
                            })
                        }
                    }
                    Event::Keyboard(iced::keyboard::Event::KeyPressed { key, modifiers, text, .. })
                        if !matches!(key, iced::keyboard::Key::Unidentified)
                            && self.join_editor_open() =>
                    {
                        use iced::keyboard::{Key, key::Named};
                        let message = match key.as_ref() {
                            Key::Named(Named::ArrowLeft) => Message::JoinKeyboardAction(JoinKey::Move(false)),
                            Key::Named(Named::ArrowRight) => Message::JoinKeyboardAction(JoinKey::Move(true)),
                            Key::Named(Named::Backspace) => Message::JoinKeyboardAction(JoinKey::Delete(true)),
                            Key::Named(Named::Delete) => Message::JoinKeyboardAction(JoinKey::Delete(false)),
                            Key::Named(Named::Enter) => Message::SubmitJoinRoom,
                            Key::Character("a" | "A") if modifiers.control() => Message::JoinKeyboardAction(JoinKey::SelectAll),
                            _ if modifiers.control() || modifiers.alt() || modifiers.logo() => return Task::none(),
                            _ => match text {
                                Some(text) => Message::JoinTyped(text.to_string()),
                                None => return Task::none(),
                            },
                        };
                        self.handle_message(message)
                    }
                    Event::Keyboard(iced::keyboard::Event::KeyPressed {
                        key, modifiers, ..
                    }) if key == Key::Named(Named::Tab)
                        && (self.dialog.is_some()
                            || matches!(self.active_tab, NavTab::About | NavTab::Settings)
                                && !self.exit_pending && self.exit_save_error.is_none()) =>
                    {
                        let focus = if modifiers.shift() {
                            iced::widget::focus_previous()
                        } else {
                            iced::widget::focus_next()
                        };
                        if self.active_tab == NavTab::About && self.dialog.is_none() {
                            focus.chain(iced::advanced::widget::operate(
                                iced::advanced::widget::operation::focusable::find_focused(),
                            ).map(Message::AboutLinkFocused))
                        } else {
                            focus
                        }
                    }
                    _ => Task::none(),
                }
            }

            Message::Skin(message) => {
                if !self.config.skin_notice_acknowledged {
                    match message {
                        skin_browser::SkinMessage::Enter =>
                            return self.open_dialog(DialogKind::SkinNotice),
                        skin_browser::SkinMessage::Leave => {}
                        _ => return Task::none(),
                    }
                }
                let animate = self.motion_enabled();
                let task = self.skins.update(message, animate, &mut self.toasts);
                task
            }
            Message::DragWindow => {
                let Some(id) = self.window_id else {
                    return Task::none();
                };
                let now = Instant::now();
                if self.last_title_press.take().is_some_and(|last| {
                    now.saturating_duration_since(last) < Duration::from_millis(350)
                }) {
                    window::toggle_maximize(id)
                } else {
                    self.last_title_press = Some(now);
                    window::drag(id)
                }
            }
            Message::MinimizeWindow => {
                let Some(id) = self.window_id else {
                    return Task::none();
                };
                self.window_minimized = true;
                let suspend = if self.active_tab == NavTab::Skins {
                    self.handle_message(Message::Skin(skin_browser::SkinMessage::Leave))
                } else {
                    Task::none()
                };
                Task::batch([suspend, window::minimize(id, true)])
            }
            Message::ToggleMaximize => self
                .window_id
                .map_or_else(Task::none, window::toggle_maximize),
            Message::CloseWindow => {
                self.log_menu.set_open(false, false);
                if self
                    .dialog
                    .as_ref()
                    .is_some_and(|dialog| matches!(dialog.kind, DialogKind::Close | DialogKind::ExitSave))
                {
                    return Task::none();
                }
                if self.exit_pending {
                    return Task::none();
                }
                if self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::Join) {
                    self.join_input = Default::default();
                }
                if self.dialog.as_ref().is_some_and(|dialog| matches!(dialog.kind, DialogKind::Relay | DialogKind::RoomSettings)) {
                    if self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::Relay) {
                        self.room_settings = None;
                    }
                    return self.interrupt_relay_dialog(DialogAfter::Open(DialogKind::Close));
                }
                self.dialog = None;
                self.open_dialog(DialogKind::Close)
            }
            Message::AboutLinkFocused(id) => {
                if self.active_tab == NavTab::About && self.dialog.is_none() {
                    self.about_link_focused(id)
                } else {
                    Task::none()
                }
            }
            Message::SettingsSection(notifications) => {
                self.select_settings_section(notifications);
                Task::none()
            }
            Message::NicknameChanged(value) => {
                if !self.nickname_saving {
                    let changed = value != self.nickname_input;
                    self.nickname_input = value;
                    if changed || !self.nickname_input.is_empty() {
                        self.nickname_touched = true;
                    }
                    if self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::Nickname) {
                        let shown = self
                            .nickname_touched
                            .then(|| settings::nickname_error(&self.nickname_input))
                            .flatten();
                        self.nickname_error_motion.sync(
                            shown,
                            Instant::now(),
                            self.motion_enabled(),
                        );
                    }
                }
                Task::none()
            }
            Message::SaveNickname => {
                let prompt = self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::Nickname);
                if self.nickname_saving || (!prompt && !self.nickname_can_save()) {
                    return Task::none();
                }
                if !crate::identity::valid_nickname(&self.nickname_input) {
                    if prompt {
                        self.nickname_touched = true;
                        self.nickname_error_motion.sync(
                            settings::nickname_error(&self.nickname_input),
                            Instant::now(),
                            self.motion_enabled(),
                        );
                    } else {
                        self.toasts.push(NICKNAME_ERROR, ToastKind::Error, None);
                    }
                    return Task::none();
                }
                self.nickname_saving = true;
                let room = matches!(self.room_snap.state_name.as_str(), "host-ok" | "guest-ok")
                    .then_some(self.room_snap.state_generation);
                let name = self.nickname_input.clone();
                let save = self.config_store.save_now(self.config_for_save());
                Task::perform(async move { (room, name, save.await) },
                    |(room, name, result)| Message::NicknameSaved(room, name, result))
            }
            Message::NicknameSaved(room, name, result) => {
                self.nickname_saving = false;
                if let Err(error) = result {
                    self.persist_config();
                    self.toasts.push(format!("名字保存失败：{error}"), ToastKind::Error, None);
                    return Task::none();
                }
                self.config.nickname.clone_from(&name);
                if self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::Nickname) {
                    return self.handle_message(Message::DialogChoice(DialogAfter::NicknameReady));
                }
                self.toasts.push("玩家名字已保存", ToastKind::Success, None);
                let Some(generation) = room.filter(|&generation| self.room_snap.in_nickname_room(generation)) else {
                    return Task::none();
                };
                self.room_nickname = Some(RoomNickname { generation, name: name.clone(), queued_at: None });
                self.nickname_saving = true;
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || controller::update_room_nickname(generation, name))
                            .await
                            .unwrap_or_else(|error| {
                                crate::logging!("Room", @WARN "Could not queue nickname update: {error}");
                                None
                            })
                    },
                    move |index| Message::RoomNicknameQueued(generation, index),
                )
            }
            Message::RoomNicknameQueued(generation, index) => {
                self.nickname_saving = false;
                if let Some(local) = self.room_nickname.as_mut().filter(|edit| edit.generation == generation) {
                    local.queued_at = index;
                }
                if index.is_some() {
                    return self.handle_message(Message::RosterChanged);
                }
                Task::none()
            }
            Message::PreviewThemeEnter(preset) => {
                let choosing = self.dialog.as_ref().is_some_and(|dialog| {
                    dialog.kind == DialogKind::ThemeSelection && !dialog.is_closing()
                });
                if choosing && self.theme_preview != Some(preset) {
                    let from = self.visual();
                    self.theme_preview = Some(preset);
                    self.theme_transition = self.motion_enabled().then(|| (Instant::now(), from));
                    self.sync_system_theme_icon();
                }
                Task::none()
            }
            Message::PreviewThemeExit(preset) => {
                if self.theme_preview == Some(preset) {
                    let from = self.visual();
                    self.theme_preview = None;
                    self.theme_transition = self.motion_enabled().then(|| (Instant::now(), from));
                    self.sync_system_theme_icon();
                }
                Task::none()
            }
            Message::SelectTheme(preset) => {
                let choosing_theme = self.dialog.as_ref().filter(|dialog| dialog.kind == DialogKind::ThemeSelection);
                if choosing_theme.is_some_and(Dialog::is_closing) {
                    return Task::none();
                }
                let first = self.config.onboarding.theme_pending && choosing_theme.is_some();
                if !first && (preset == self.config.appearance.theme
                    || (!self.automation_active() && (self.active_tab != NavTab::Settings
                        || self.notification_settings)))
                {
                    return Task::none();
                }
                let from = self.visual();
                let already_settled = self.theme_transition.is_none()
                    && self.theme_preview.unwrap_or(self.config.appearance.theme) == preset;
                self.theme_preview = None;
                self.theme_transition =
                    (self.motion_enabled() && !already_settled).then(|| (Instant::now(), from));
                self.config.appearance.theme = preset;
                set_tray_appearance(&self.config.appearance);
                if first {
                    self.config.onboarding.theme_pending = false;
                    self.persist_config();
                    self.handle_message(Message::DialogChoice(DialogAfter::ThemeReady))
                } else {
                    self.persist_config();
                    Task::none()
                }
            }
            Message::AnimateLogo => {
                if self.motion_enabled() {
                    let now = Instant::now();
                    let current = self.logo_motion.map_or(0.0, |(start, from)| logo::separation(start, now, from));
                    self.logo_motion = Some((now, current));
                }
                Task::none()
            }
            Message::OpenWindowMenu => {
                let animate = self.motion_enabled();
                self.log_menu.open_window(self.menu_cursor_x, animate);
                Task::none()
            }
            Message::ToggleLogMenu => {
                self.log_menu.toggle(self.motion_enabled());
                Task::none()
            }
            Message::CloseLogMenu => {
                self.log_menu.set_open(false, self.motion_enabled());
                Task::none()
            }
            Message::ActivateTab(tab) | Message::SelectTab(tab) | Message::SelectTabByKey(tab) => {
                if self.onboarding.blocks_main() || self.startup_locked()
                    || self.first_dock_started.is_some() || self.dialog.is_some()
                {
                    return Task::none();
                }
                self.dock_keyboard_focus = matches!(message, Message::SelectTabByKey(_)).then_some(tab);
                let now = self.navigation_time(Instant::now());
                if !matches!(message, Message::SelectTab(_)) {
                    self.dock_icon_motion = self.motion_enabled()
                        .then(|| dock::IconAnimation::start(tab, now, self.dock_icon_motion));
                } else if tab != self.active_tab {
                    self.dock_icon_motion = None;
                }
                if tab == self.active_tab {
                    return Task::none();
                }
                self.dock_transition = dock_index(tab).and_then(|target| {
                    let from = self.dock_position(now).unwrap_or(target);
                    (self.motion_enabled() && (target - from).abs() > f32::EPSILON)
                        .then_some((now, from, target))
                });
                if self.dock_transition.is_some() {
                    self.last_anim_frame = Some(now);
                    if perf_enabled() {
                        self.pending_action_start = Some(("dock_switch", now));
                    }
                }
                if self.motion_enabled() {
                    let offsets = self.page_offsets(now);
                    let current = dock_index(self.active_tab).unwrap_or_default() as usize;
                    let target = dock_index(tab).unwrap_or_default() as usize;
                    let offsets = retarget_pages(offsets, current, target);
                    let distance = offsets[target];
                    self.page_transition = (distance.abs() > f32::EPSILON)
                        .then_some((now, offsets, distance));
                } else {
                    self.page_transition = None;
                }
                let previous = self.active_tab;
                self.dismiss_setting_menu();
                self.active_tab = tab;
                let leaving = match previous {
                    NavTab::Skins => self.handle_message(Message::Skin(skin_browser::SkinMessage::Leave)),
                    _ => Task::none(),
                };
                let entering = match tab {
                    NavTab::Skins => self.handle_message(Message::Skin(skin_browser::SkinMessage::Enter)),
                    _ => Task::none(),
                };
                Task::batch([leaving, entering])
            }

            Message::Toast(message) => {
                self.toasts.interact(message, self.motion_enabled());
                Task::none()
            }
            Message::OpenExternalUrl(url) => {
                if let Err(e) = open_external_https_url(&url) {
                    self.toasts.push(e, ToastKind::Error, None);
                }
                Task::none()
            }

            Message::CopyText(value, label) => {
                self.toasts.push(label, ToastKind::Success, None);
                iced::clipboard::write(value)
            }

            Message::CopyInvite(value) => {
                #[cfg(windows)]
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            clipboard_win::set_clipboard(clipboard_win::formats::Unicode, value)
                                .is_ok()
                        })
                        .await
                        .unwrap_or(false)
                    },
                    Message::InviteCopied,
                );
                #[cfg(not(windows))]
                iced::clipboard::write(value.clone()).chain(
                    iced::clipboard::read().map(move |read| {
                        Message::InviteCopied(read.as_deref() == Some(&value))
                    }),
                )
            }

            Message::Release(event) => self.release_event(event),

            Message::InviteCopied(copied) => {
                if copied {
                    self.invite_copied_at = Some(Instant::now());
                }
                let (text, kind) = if copied {
                    ("复制好邀请码啦！发给朋友愉快联机叭~", ToastKind::Success)
                } else {
                    ("无法写入剪贴板，请重试", ToastKind::Error)
                };
                self.toasts.push(text, kind, None);
                Task::none()
            }

            // Room actions
            Message::ClickCreateRoom => self.press_room_action(true),

            Message::RoomNameChanged(v) => {
                if self.dialog.as_ref().is_none_or(|dialog| dialog.kind != DialogKind::Create) {
                    return Task::none();
                }
                self.room_name_input = edit_room_name(&v);
                self.create_error_motion.sync(
                    room_name_error(&self.room_name_input),
                    Instant::now(),
                    self.motion_enabled(),
                );
                Task::none()
            }

            Message::RollRoomName => {
                const NAMES: &[&str] = &[
                    "橘子汽水小屋", "今天一起挖矿", "月亮下的方块", "白桦森林小屋",
                    "甜甜的冒险岛", "星星掉进草地", "河边篝火小屋", "云朵上的农场",
                ];
                use rand_core::{OsRng, TryRngCore};
                let choices: Vec<_> = NAMES.iter().copied()
                    .filter(|name| *name != self.room_name_input).collect();
                let draw = OsRng.try_next_u32().unwrap_or_default() as usize;
                self.room_name_input = choices[draw % choices.len()].into();
                self.create_error_motion.sync(
                    room_name_error(&self.room_name_input),
                    Instant::now(),
                    self.motion_enabled(),
                );
                let previous = self.dice.map_or(0, |(_, face)| face);
                self.dice = Some((Instant::now(), (previous + 1 + draw % 5) % 6));
                Task::none()
            }

            Message::ExitRoomFinished(true) => self.flush_exit_config(),
            Message::ExitRoomFinished(false) => {
                self.release.installing = false;
                self.exit_pending = false;
                self.toasts.push("房间状态已变化或正在清理，请重新确认", ToastKind::Info, None);
                self.handle_message(Message::PollRoomTick)
            }
            Message::ExitFinished(Ok(())) => self.complete_exit(),
            Message::ExitFinished(Err(error)) => {
                self.release.installing = false;
                self.exit_pending = false;
                self.exit_save_error = Some(error);
                self.dialog = None;
                self.kick_prompt = None;
                let dialog = self.open_dialog(DialogKind::ExitSave);
                Task::batch([dialog, self.handle_message(Message::Tray(TrayAction::Restore))])
            }

            Message::AdjustRoomMaxPlayers(delta) => {
                let t0 = Instant::now();
                let min_allowed = self.room_snap.players.len().max(MIN_ROOM_CAPACITY);
                let next = (self.room_max_players as i32 + delta)
                    .clamp(min_allowed as i32, MAX_ROOM_CAPACITY as i32)
                    as usize;
                self.room_max_players = next;
                self.config.room_default_max_players = next;
                // Coalesce writes asynchronously so the UI thread never blocks on `sync_all`
                self.persist_config();
                if perf_enabled() {
                    record_event(
                        "stepper_click_us",
                        json!({ "us": t0.elapsed().as_micros(), "next": next }),
                    );
                }
                Task::none()
            }

            Message::ClickShowJoin => self.press_room_action(false),

            Message::JoinTyped(value) => {
                if self.join_editor_open() {
                    let animate = self.motion_enabled();
                    self.join_input.type_text(&value, Instant::now(), animate);
                }
                Task::none()
            }

            Message::JoinClipboardRead(generation, value) => {
                if generation == self.join_generation {
                    return self.handle_message(Message::JoinPaste(value));
                }
                Task::none()
            }

            Message::JoinPaste(value) => {
                if !self.join_editor_open() {
                    return Task::none();
                }
                if value.trim().to_ascii_uppercase().starts_with("TL1.") {
                    self.toasts.push("联机版本不兼容", ToastKind::Error, None);
                } else if let Some(code) = normalize_join_paste(&value) {
                    let animate = self.motion_enabled();
                    self.join_input.fill(&code, Instant::now(), animate);
                } else if !value.trim().is_empty() {
                    self.join_input.mark_invalid(Instant::now(), self.motion_enabled());
                }
                Task::none()
            }

            Message::JoinCellFocus(index) => {
                if self.join_editor_open() {
                    self.join_input.move_focus(index, Instant::now(), self.motion_enabled());
                }
                Task::none()
            }

            Message::JoinKeyboardAction(action) => {
                if self.join_editor_open() {
                    let animate = self.motion_enabled();
                    match action {
                        JoinKey::Move(forward) => {
                            let index = if forward { self.join_input.focus + 1 } else { self.join_input.focus.saturating_sub(1) };
                            self.join_input.move_focus(index, Instant::now(), self.motion_enabled());
                        }
                        JoinKey::Delete(backwards) => self.join_input.delete(backwards, Instant::now(), animate),
                        JoinKey::SelectAll => self.join_input.selected = true,
                    }
                }
                Task::none()
            }

            Message::SubmitJoinRoom => self.submit_join(),

            Message::LeaveRoom => {
                if self.join_attempt.is_some() {
                    return self.cancel_join();
                }
                if self.close_room_pending || self.host_close.is_some() || matches!(
                    self.room_snap.state_name.as_str(), "host-closing" | "room-closed" | "room-game-ended" | "room-kicked"
                ) {
                    return Task::none();
                }
                if self.room_snap.state_name == "host-ok" {
                    if self.dialog.is_some() || self.room_snap.lifecycle_id.is_none() {
                        return Task::none();
                    }
                    self.close_room_id.clone_from(&self.room_snap.lifecycle_id);
                    return self.open_dialog(DialogKind::CloseRoom);
                }
                if self.room_snap.state_name == "guest-ok" {
                    return self.open_dialog(DialogKind::LeaveRoom(self.room_snap.state_generation));
                }
                if let Some(attempt) = self.room_snap.attempt {
                    self.close_room_pending = true;
                    return Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || controller::cancel_desktop_room_start(attempt))
                                .await.unwrap_or(false)
                        },
                        Message::RoomCloseFinished,
                    );
                }
                self.leave_room(self.room_snap.state_generation)
            }

            Message::RoomCloseFinished(closed) => {
                self.close_room_pending = false;
                if !closed {
                    self.toasts.push("房间已结束或已切换", ToastKind::Info, None);
                }
                self.handle_message(Message::PollRoomTick)
            }

            Message::HostCloseFinished(id, result) => {
                let Some(close) = self.host_close.as_mut().filter(|close| close.id == id) else {
                    return Task::none();
                };
                match result {
                    Ok(()) | Err(controller::CloseRoomError::RoomChanged) => {
                        self.host_close = None;
                        if self.room_snap.state_name == "waiting" {
                            self.closing_view_at = None;
                        }
                    }
                    Err(error) => close.error = Some(error),
                }
                self.handle_message(Message::PollRoomTick)
            }

            Message::RetryHostClose => {
                let id = self.host_close.as_ref()
                    .filter(|close| close.error.is_some())
                    .filter(|close| self.room_snap.state_name == "host-ok"
                        && self.room_snap.lifecycle_id.as_ref() == Some(&close.id))
                    .map(|close| close.id.clone());
                id.map_or_else(Task::none, |id| self.start_host_close(id))
            }

            Message::DismissHostCloseError => {
                if self.host_close.as_ref().is_some_and(|close| close.error.is_some()) {
                    self.host_close = None;
                    if self.room_snap.state_name != "host-closing" {
                        self.closing_view_at = None;
                    }
                }
                Task::none()
            }

            Message::ReturnFromClosedRoom => {
                if !matches!(self.room_snap.state_name.as_str(), "room-closed" | "room-kicked" | "room-game-ended") || self.close_room_pending {
                    return Task::none();
                }
                let Some(id) = self.room_snap.lifecycle_id.clone() else {
                    return Task::none();
                };
                self.close_room_pending = true;
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || controller::acknowledge_room_close(&id))
                            .await
                            .unwrap_or(false)
                    },
                    Message::RoomCloseFinished,
                )
            }

            Message::OpenRoomSettings => {
                if self.dialog.is_some() || self.exit_pending || self.close_room_pending {
                    return Task::none();
                }
                let snapshot = &self.room_snap;
                if let (Some(room_id), Some(roster)) = (&snapshot.lifecycle_id, &snapshot.roster)
                    && snapshot.relay_target().is_some()
                {
                    self.room_settings = Some(RoomSettings {
                        room_id: room_id.clone(), hosting: snapshot.state_name == "host-ok",
                        name: roster.room_name.clone(), capacity: roster.capacity,
                        saving: false, error: None,
                    });
                    return self.open_dialog(DialogKind::RoomSettings);
                }
                Task::none()
            }
            Message::EditRoomSettingsName(name) => {
                if let Some(editor) = self.room_settings.as_mut().filter(|editor| editor.hosting && !editor.saving) {
                    editor.name = edit_room_name(&name);
                    editor.error = None;
                }
                Task::none()
            }
            Message::EditRoomSettingsCapacity(delta) => {
                let minimum = self.minimum_room_capacity();
                if let Some(editor) = self.room_settings.as_mut().filter(|editor| editor.hosting && !editor.saving) {
                    editor.capacity = (editor.capacity as i32 + delta.signum())
                        .clamp(minimum as i32, MAX_ROOM_CAPACITY as i32) as usize;
                    editor.error = None;
                }
                Task::none()
            }
            Message::RoomSettingsSaved(room_id, result) => {
                let Some(editor) = self.room_settings.as_mut().filter(|editor| editor.room_id == room_id && editor.saving) else {
                    return Task::none();
                };
                if self.room_snap.lifecycle_id.as_deref() != Some(&room_id) {
                    return Task::none();
                }
                editor.saving = false;
                match result {
                    Ok((index, updated)) => {
                        self.room_snap.state_index = self.room_snap.state_index.max(index);
                        if let Some(roster) = &mut self.room_snap.roster {
                            roster.room_name = updated.room_name;
                            roster.capacity = updated.capacity;
                        }
                        if self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::RoomSettings) {
                            self.close_dialog(DialogAfter::Dismiss)
                        } else { Task::none() }
                    }
                    Err(error) => {
                        editor.error = Some(error);
                        logging!("room", @WARN "Room settings update refused");
                        self.trigger_immediate_room_poll()
                    }
                }
            }
            Message::SetRelayPreference(allow) => {
                let in_settings = self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::RoomSettings && !dialog.is_closing());
                if (self.dialog.is_some() && !in_settings) || self.relay_busy || self.relay_saving.is_some()
                    || self.close_room_pending || self.exit_pending
                {
                    return Task::none();
                }
                let target = self.room_snap.relay_target();
                if allow {
                    if in_settings { self.close_dialog(DialogAfter::RelayPrompt) }
                    else { self.open_relay_modal(target) }
                } else {
                    self.save_relay_preference(target, false)
                }
            }
            Message::RelayPreferenceSaved(target, allow, result) => {
                self.relay_saving = None;
                match result {
                    Ok(()) => {
                        self.config.relay_onboarding_done = true;
                        self.config.relay_preference_enabled = allow;
                        if allow { logging!("relay", "Player relay authorization accepted"); }
                        else { logging!("relay", "Player relay authorization declined"); }
                    }
                    Err(error) => {
                        crate::logging!("Relay", @WARN "Could not save relay preference: {error}");
                        self.toasts.push("联机互助设置保存失败", ToastKind::Error, None);
                        if !allow {
                            self.config.relay_onboarding_done = true;
                            self.config.relay_preference_enabled = false;
                        }
                        self.persist_config();
                        if allow {
                            return Task::none();
                        }
                    }
                }
                match target {
                    Some(target) if self.room_snap.relay_target().as_ref() == Some(&target)
                        && !self.close_room_pending && !self.exit_pending
                        && (allow || self.room_snap.relay_allow || self.room_snap.relay_sync_state != "synced") =>
                    {
                        self.relay_auto_session = Some(target.1);
                        self.apply_current_room_relay(target, Some(allow), allow.then_some(relay_budget::INITIAL_RATE))
                    }
                    _ => Task::none(),
                }
            }

            Message::PollRoomResult(mut snap) => {
                self.room_poll_in_flight = false;
                if snap.state_index < self.room_snap.state_index
                    || snap.attempt.is_some() && snap.attempt == self.cancelled_join_attempt
                {
                    return Task::none();
                }
                if self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::Kick)
                    && self.kick_prompt.as_ref().is_some_and(|prompt| {
                        snap.lifecycle_id.as_deref() != Some(&prompt.room_id) || snap.state_name != "host-ok"
                    })
                {
                    self.dialog = None;
                }
                if snap.relay_session != self.room_snap.relay_session {
                    self.invite_copied_at = None;
                    self.relay_busy = false;
                    self.relay_sample_in_flight = false;
                    self.relay_sample = None;
                    self.relay_recovery_since = None;
                } else if snap.relay_revision < self.room_snap.relay_revision {
                    snap.relay_revision = self.room_snap.relay_revision;
                    snap.relay_allow = self.room_snap.relay_allow;
                    snap.relay_sync_state.clone_from(&self.room_snap.relay_sync_state);
                }
                let room_ended = matches!(snap.state_name.as_str(), "room-closed" | "room-kicked" | "room-game-ended");
                let entered_closed = room_ended && (self.room_snap.state_name != snap.state_name
                    || self.room_snap.lifecycle_id != snap.lifecycle_id);
                if self.room_snap.state_name == "host-ok"
                    && (snap.state_name != "host-ok" || snap.lifecycle_id != self.room_snap.lifecycle_id)
                {
                    self.close_room_id = None;
                    let animate = self.motion_enabled();
                    if let Some(dialog) = self.dialog.as_mut().filter(|dialog| dialog.kind == DialogKind::CloseRoom) {
                        if animate {
                            dialog.close(Instant::now(), DialogAfter::Dismiss);
                        } else {
                            self.dialog = None;
                        }
                    }
                }
                if snap.state_name == "host-closing" {
                    self.host_close = None;
                    self.closing_view_at.get_or_insert_with(Instant::now);
                } else if snap.state_name != "host-ok" || snap.lifecycle_id != self.room_snap.lifecycle_id {
                    self.host_close = None;
                    self.closing_view_at = None;
                }
                if snap.relay_rate_mib_s > 0.0 {
                    self.cached_relay_rate_mib_s = snap.relay_rate_mib_s;
                }

                let join_attempt = self.join_attempt.filter(|attempt| attempt.matches(&snap));
                let join_dialog = self.dialog.as_ref().filter(|dialog| dialog.kind == DialogKind::Join);
                let join_open = join_dialog.is_some_and(|dialog| !dialog.is_closing());
                if let Some(ex) = snap.exception_type {
                    if self.last_exception_notified != Some(ex) {
                        self.last_exception_notified = Some(ex);
                        let msg = room_exception_message(ex);
                        if self.join_attempt.is_none() || join_dialog.is_none() {
                            if self.room_start_pending || Self::waiting_hint(&self.room_snap.state_name).is_some() {
                                self.room_flow_error = Some(msg);
                            } else {
                                self.toasts.push(msg, ToastKind::Error, None);
                            }
                        }
                    }
                } else {
                    self.last_exception_notified = None;
                }

                if !snap.network_adapters.is_empty() {
                    self.network_adapters = snap.network_adapters.clone();
                }
                self.port_map_status_text = snap.port_map_status_text.clone();
                self.egress_status_text = snap.egress_status_text.clone();

                let animate_members = self.motion_enabled() && matches!(self.active_tab, NavTab::Play);
                let active_roster = matches!(snap.state_name.as_str(), "host-ok" | "guest-ok")
                    .then_some(snap.roster.as_ref()).flatten();
                if animate_members && active_roster.is_none()
                    && matches!(self.room_snap.state_name.as_str(), "host-ok" | "guest-ok")
                {
                    self.keep_departing_room();
                }
                if self.room_nickname.as_ref().is_some_and(|edit| {
                    !snap.in_nickname_room(edit.generation)
                        || (edit.queued_at.is_some_and(|index| snap.state_index >= index)
                            && !snap.nickname_pending
                            && active_roster.is_some_and(|roster| roster.members.iter().any(|player| {
                                player.name == edit.name && self.identity.as_ref()
                                    .is_some_and(|id| id.public_key_hex == player.id)
                            })))
                }) {
                    self.room_nickname = None;
                }
                self.room_members.sync(snap.state_generation, active_roster, self.window_width, Instant::now(), animate_members);
                if snap != self.room_snap {
                    if snap.state_name != self.room_snap.state_name
                        && let Scene::Guide(guide) = &mut self.onboarding
                    {
                        guide.invalidate(Instant::now());
                    }
                    if self.room_snap.state_name == "guest-ok" && snap.state_name != "guest-ok"
                        && self.join_attempt.is_none()
                    {
                        self.join_input = Default::default();
                    }
                    self.room_snap = snap;
                }
                let settings_expired = self.room_settings.as_ref().is_some_and(|editor| {
                    self.room_snap.lifecycle_id.as_deref() != Some(&editor.room_id)
                        || self.room_snap.relay_target().is_none()
                });
                if settings_expired {
                    if !self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::RoomSettings) {
                    if self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::Relay) {
                        self.room_settings = None;
                    }
                    }
                    if !room_ended || !entered_closed {
                        return self.interrupt_relay_dialog(DialogAfter::Dismiss);
                    }
                }
                if join_open && let Some(error) = join_attempt.and_then(|attempt| attempt.failure(&self.room_snap)) {
                    self.join_attempt = None;
                    self.join_input.error = Some(error);
                    let clear_closed_room = if room_ended {
                        self.handle_message(Message::ReturnFromClosedRoom)
                    } else {
                        Task::none()
                    };
                    return clear_closed_room;
                }
                if room_ended && (entered_closed || join_attempt.is_some()) && !self.exit_pending {
                    if (self.join_attempt.is_some() && join_attempt.is_none())
                        || join_attempt.is_some_and(|attempt| attempt.cancelling)
                    {
                        return Task::none();
                    }
                    self.join_input = Default::default();
                    self.join_attempt = None;
                    self.room_flow_error = None;
                    if self.dialog.as_ref().is_some_and(|dialog| matches!(dialog.kind, DialogKind::Relay | DialogKind::RoomSettings)) {
                        return self.interrupt_relay_dialog(DialogAfter::Open(DialogKind::RoomEnded));
                    }
                    self.dialog = None;
                    let lobby = self.handle_message(Message::SelectTab(NavTab::Play));
                    return Task::batch([lobby, self.open_dialog(DialogKind::RoomEnded)]);
                }
                if self.relay_modal.as_ref().is_some_and(|relay| {
                    relay.room.is_some() && relay.room != self.room_snap.relay_target()
                }) {
                    return self.interrupt_relay_dialog(DialogAfter::Dismiss);
                }
                if join_attempt.is_some_and(|attempt| !attempt.cancelling) {
                    if self.room_snap.state_name == "guest-ok" {
                        if self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::Join) {
                            return self.close_dialog(DialogAfter::Dismiss);
                        }
                        self.join_input = Default::default();
                        self.join_attempt = None;
                    } else if self.room_snap.exception_type.is_some() {
                        self.join_attempt = None;
                    }
                }
                self.sync_relay_preference()
            }

            Message::ResetE2eTrustClicked => {
                let (Some(rid), Some(alert)) = (
                    self.room_snap.room_id.clone(),
                    self.room_snap.e2e_alert.clone(),
                ) else {
                    return Task::none();
                };
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            controller::reset_e2e_trust(
                                "reset_e2e_trust",
                                &rid,
                                alert.peer_id,
                                alert.endpoint,
                                Some(&alert.expected_fp),
                                Some(&alert.observed_fp),
                                false,
                                None,
                                false,
                            )
                            .map(|_| ())
                            .map_err(|(_, _, msg)| msg)
                        })
                        .await
                        .unwrap_or_else(|_| Err("信任重置失败".into()))
                    },
                    Message::ResetE2eTrustDone,
                )
            }

            Message::ResetE2eTrustDone(res) => {
                match res {
                    Ok(()) => self
                        .toasts
                        .push("已重新信任该节点", ToastKind::Success, None),
                    Err(e) => self.toasts.push(e, ToastKind::Error, None),
                }
                Task::none()
            }

            // Mutual relay modal and settings
            Message::RelayModalConfirm => {
                if self
                    .relay_modal
                    .as_ref()
                    .is_some_and(|relay| relay.is_ready())
                {
                    self.handle_message(Message::DialogChoice(DialogAfter::Relay(true)))
                } else {
                    Task::none()
                }
            }

            Message::RelayModalDecline => {
                self.handle_message(Message::DialogChoice(DialogAfter::Relay(false)))
            }

            Message::SampleRelayBudget => {
                if self.relay_sample_in_flight
                    || self.relay_busy
                    || self.relay_saving.is_some()
                    || !self.config.relay_preference_enabled
                    || !self.room_snap.relay_allow
                {
                    return Task::none();
                }
                let Some(target) = self.room_snap.relay_target() else {
                    return Task::none();
                };
                self.relay_sample_in_flight = true;
                Task::perform(
                    async {
                        tokio::task::spawn_blocking(relay_budget::Sample::collect)
                            .await
                            .ok()
                    },
                    move |sample| Message::RelayBudgetSampled(target.clone(), sample),
                )
            }
            Message::RelayBudgetSampled(target, sample) => {
                if self.room_snap.relay_target().as_ref() != Some(&target) {
                    return Task::none();
                }
                self.relay_sample_in_flight = false;
                if self.relay_busy || self.relay_saving.is_some()
                    || !self.config.relay_preference_enabled
                    || !self.room_snap.relay_allow
                    || self.room_snap.relay_sync_state != "synced"
                {
                    return Task::none();
                }
                let Some(sample) = sample else {
                    return Task::none();
                };
                let rate = sample.rate(
                    self.relay_sample.replace(sample),
                    self.room_snap.state_name == "host-ok",
                    self.room_snap.players.len(),
                    self.room_snap.relay_link_busy,
                );
                let current = self.cached_relay_rate_mib_s;
                if (rate - current).abs() < 0.125 {
                    self.relay_recovery_since = None;
                    return Task::none();
                }
                let rate = if rate > current {
                    // Step up only with sustained headroom, step down immediately under pressure
                    let since = self.relay_recovery_since.get_or_insert_with(Instant::now);
                    if since.elapsed() < Duration::from_secs(16) {
                        return Task::none();
                    }
                    rate.min(current + 0.125)
                } else {
                    rate
                };
                self.relay_recovery_since = None;
                self.apply_current_room_relay(target, None, Some(rate))
            }

            Message::TogglePortMapInSettings => {
                if !self.config.port_mapping_authorized {
                    return self.open_dialog(DialogKind::PortMap);
                }
                self.config.port_mapping_authorized = false;
                self.port_map_status_text = "已关闭".into();
                crate::net::set_port_map_authorization(false);
                self.persist_config();
                self.toasts
                    .push("已关闭自动端口映射", ToastKind::Info, None);
                Task::none()
            }

            Message::NetworkAdaptersLoaded(adapters, stage_label, egress_label) => {
                self.network_adapters = adapters;
                self.port_map_status_text = stage_label;
                self.egress_status_text = egress_label;
                Task::none()
            }

            Message::RelayPolicyDone(session, res) => {
                if self.room_snap.relay_session != Some(session) {
                    return Task::none();
                }
                self.relay_busy = false;
                if let Ok(value) = &res
                    && let Some(auth) = value.get("room_relay_auth")
                {
                    if let Some(allow) = auth.get("allow_relay").and_then(Value::as_bool) {
                        self.room_snap.relay_allow = allow;
                        let kib = (self.room_snap.relay_rate_mib_s * 1024.0).round() as u32;
                        logging!("relay", "Player relay policy: enabled={}, rate_kib_s={}", allow, kib);
                    }
                    if let Some(revision) = auth.get("policy_revision").and_then(Value::as_u64) {
                        self.room_snap.relay_revision = revision;
                    }
                    if let Some(sync) = auth.get("sync_state").and_then(Value::as_str) {
                        self.room_snap.relay_sync_state = sync.into();
                    }
                }
                if let Err((_, status, detail)) = res {
                    crate::logging!("Relay", @WARN "Relay policy failed ({status}): {detail}");
                    self.room_snap.relay_sync_state = "uncertain".into();
                    let short = match status.as_str() {
                        "revoke_unconfirmed" | "relay_state_uncertain" => "联机互助状态未确认",
                        "relay_safe_stopped" => {
                            logging!("relay", @WARN "Player relay safely disabled");
                            "联机互助已安全停用"
                        }
                        "persist_failed_rolled_back" => "限速保存失败 已回滚",
                        "persist_and_rollback_failed" => "联机互助状态未确认",
                        "room_session_changed" => "房间状态已变化",
                        _ => "联机互助设置失败",
                    };
                    self.toasts.push(short, ToastKind::Error, None);
                }
                let reload_rate = Task::perform(
                    async {
                        tokio::task::spawn_blocking(|| {
                            easytier::get_relay_preferences().rate_limit_mib_s
                        })
                        .await
                        .unwrap_or(4.0)
                    },
                    Message::RelayRateLoaded,
                );
                Task::batch([reload_rate, self.trigger_immediate_room_poll()])
            }

            Message::ConfigSaved {
                ok_msg,
                err_msg,
                result,
            } => {
                match result {
                    Ok(()) => self.toasts.push(ok_msg, ToastKind::Success, None),
                    Err(_) => self.toasts.push(err_msg, ToastKind::Error, None),
                }
                Task::none()
            }

            Message::OpenLogsFolder => {
                self.log_menu.set_open(false, self.motion_enabled());
                if let Err(e) = open_directory_in_explorer(&APP_PATHS.logs) {
                    self.toasts.push(e, ToastKind::Error, None);
                }
                Task::none()
            }
            Message::ExportLogs => {
                self.log_menu.set_open(false, self.motion_enabled());
                #[cfg(windows)]
                return Task::perform(async {
                    tokio::task::spawn_blocking(|| {
                        let name = format!("Lanori-logs-{}.zip", chrono::Local::now().format("%Y%m%d-%H%M%S"));
                        let target = crate::platform::skin_files::save_dialog("导出日志", &name, "ZIP 压缩包", "*.zip", "zip")
                            .map_err(|_| ())?;
                        let Some(target) = target else { return Ok(false) };
                        crate::logging_windows::export(&APP_PATHS.logs, &target).map_err(|_| ())?;
                        Ok(true)
                    }).await.unwrap_or(Err(()))
                }, Message::LogsExported);
                #[cfg(not(windows))]
                Task::none()
            }
            #[cfg(windows)]
            Message::LogsExported(result) => {
                match result {
                    Ok(true) => self.toasts.push("日志已导出", ToastKind::Success, None),
                    Ok(false) => {}
                    Err(()) => self.toasts.push("日志导出失败", ToastKind::Error, None),
                }
                Task::none()
            }

            Message::RebuildCorruptIdentity => Task::perform(
                async {
                    tokio::task::spawn_blocking(|| {
                        LocalIdentity::rebuild_after_explicit_confirmation(&APP_PATHS)
                    })
                    .await
                    .unwrap_or_else(|_| Err("身份重建失败".into()))
                },
                Message::IdentityRebuilt,
            ),

            Message::IdentityRebuilt(res) => {
                match res {
                    Ok(id) => {
                        self.identity = Some(id);
                        self.identity_error = None;
                        self.toasts.push("身份已重建", ToastKind::Success, None);
                    }
                    Err(e) => self.toasts.push(e, ToastKind::Error, None),
                }
                Task::none()
            }

        }
    }

    fn trigger_immediate_room_poll(&mut self) -> Task<Message> {
        if self.room_poll_in_flight {
            return Task::none();
        }
        self.room_poll_in_flight = true;
        Task::perform(
            async move {
                tokio::task::spawn_blocking(poll_room_snapshot)
                    .await
                    .unwrap_or_default()
            },
            Message::PollRoomResult,
        )
    }

    fn press_room_action(&mut self, create: bool) -> Task<Message> {
        if !self.room_entry_allowed() || self.dialog.is_some() || self.room_start_pending
            || self.active_tab != NavTab::Play || self.play_transition_active(Instant::now())
            || !matches!(self.room_snap.state_name.as_str(), "waiting" | "exception")
        {
            return Task::none();
        }
        if self.motion_enabled() {
            self.room_flash = Some((Instant::now(), create));
        }
        self.open_dialog(if create { DialogKind::Create } else { DialogKind::Join })
    }

    /// Open modal immediately on click without waiting for full-window capture or CPU blur
    fn open_dialog(&mut self, kind: DialogKind) -> Task<Message> {
        if self.dialog.is_some() {
            return Task::none();
        }
        if self.exit_pending || (matches!(kind, DialogKind::Create | DialogKind::Join) && !self.room_entry_allowed()) {
            return Task::none();
        }
        if kind == DialogKind::Close {
            self.exit_keyboard_focus = None;
            let Some(state) = controller::AppState::try_acquire_for(Duration::from_millis(25)) else {
                self.toasts.push("正在处理房间状态，请稍后再试", ToastKind::Info, None);
                return Task::none();
            };
            let prompt = match state.as_ref() {
                controller::AppState::HostOk { .. } => "你还在开着房间呢！是否关闭？",
                controller::AppState::GuestOk { .. } => "你还在房间里呢！！是否退出软件？",
                _ => "要退出 Lanori 吗？",
            };
            let (index, sharing) = state.index();
            self.exit_room = Some((index - sharing, prompt));
        }
        let continues_room_panel = dialogs::room_form(kind) && self.room_flow().is_some();
        if matches!(kind, DialogKind::Create | DialogKind::Join) {
            self.room_flow_error = None;
        }
        if kind == DialogKind::Create {
            self.create_error_motion.snap(room_name_error(&self.room_name_input));
        }
        if kind == DialogKind::Nickname {
            self.nickname_touched = false;
            self.nickname_error_motion.snap(None);
        }
        if kind == DialogKind::ThemeSelection {
            self.theme_preview = None;
        }
        if kind == DialogKind::Join {
            self.join_input = Default::default();
            self.join_generation += 1;
        }
        let now = Instant::now();
        self.log_menu.set_open(false, false);
        self.dismiss_setting_menu();
        self.dialog = Some(Dialog::open(kind, now, continues_room_panel || !self.motion_enabled()));
        self.last_anim_frame = Some(now);
        if perf_enabled() {
            self.pending_action_start = Some(("dialog_open", now));
            record_event(
                "dialog_open_trigger",
                json!({ "kind": format!("{kind:?}") }),
            );
        }
        if matches!(kind, DialogKind::Create | DialogKind::Nickname) {
            self.pending_dialog_focus = Some(kind);
        } else {
            self.pending_dialog_focus = None;
        }
        focus_dialog_input(kind)
    }

    fn open_relay_modal(&mut self, room: Option<(String, u64)>) -> Task<Message> {
        if self.dialog.is_some() || self.exit_pending {
            return Task::none();
        }
        if let Some((_, session)) = &room {
            self.relay_prompted_session = Some(*session);
        }
        self.relay_modal = Some(RelayModalState {
            opened_at: Instant::now(),
            room,
        });
        self.open_dialog(DialogKind::Relay)
    }

    fn join_editor_open(&self) -> bool {
        self.join_attempt.is_none() && self.dialog.as_ref().is_some_and(|dialog| {
            dialog.kind == DialogKind::Join && !dialog.is_closing()
        })
    }

    fn can_submit_join(&self) -> bool {
        self.join_input.can_submit() && self.join_editor_open()
            && !self.room_start_pending && self.room_entry_allowed()
    }

    fn submit_join(&mut self) -> Task<Message> {
        if !self.can_submit_join() {
            return Task::none();
        }
        let Some(code) = controller::scaffolding::canonical_code(&self.join_input.code()) else {
            self.join_input.mark_invalid(Instant::now(), self.motion_enabled());
            return Task::none();
        };
        self.start_join_room(code)
    }

    fn cancel_join(&mut self) -> Task<Message> {
        let Some(attempt) = self.join_attempt.as_mut().filter(|attempt| !attempt.cancelling) else {
            return Task::none();
        };
        attempt.cancelling = true;
        match attempt.controller_id {
            Some(id) => self.cancel_join_request(id),
            None => Task::none(),
        }
    }

    fn cancel_join_request(&mut self, id: u32) -> Task<Message> {
        self.cancelled_join_attempt = Some(id);
        let generation = self.join_generation;
        Task::perform(
            async move {
                let _ = tokio::task::spawn_blocking(move || controller::cancel_desktop_room_start(id)).await;
            },
            move |_| Message::JoinCancelFinished(generation),
        )
    }

    fn finish_cancelled_join(&mut self) -> Task<Message> {
        self.room_flow_error = None;
        let close = if self.dialog.as_ref().is_some_and(|dialog| dialog.kind == DialogKind::Join) {
            self.close_dialog(DialogAfter::Dismiss)
        } else {
            self.join_input = Default::default();
            self.join_attempt = None;
            Task::none()
        };
        Task::batch([close, self.trigger_immediate_room_poll()])
    }

    fn exit_program(&mut self) -> Task<Message> {
        self.exit_with_room(None)
    }

    fn exit_with_room(&mut self, expected: Option<u32>) -> Task<Message> {
        if self.exit_pending {
            return Task::none();
        }
        if self.exit_save_error.is_some() {
            return self.handle_message(Message::Tray(TrayAction::Restore));
        }
        if self.room_start_pending {
            self.toasts.push("正在启动房间，请稍后再试", ToastKind::Info, None);
            return Task::none();
        }
        self.exit_pending = true;
        self.release.cancel_checks();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || controller::shutdown_desktop_room_at(expected))
                    .await.unwrap_or(false)
            },
            Message::ExitRoomFinished,
        )
    }

    fn flush_exit_config(&mut self) -> Task<Message> {
        self.exit_pending = true;
        let store = self.config_store.clone();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || store.shutdown_and_flush(Duration::from_secs(2)))
                    .await
                    .map_err(|_| "配置保存任务异常".to_owned())?
                    .map_err(|error| error.message().to_owned())
            },
            Message::ExitFinished,
        )
    }

    fn complete_exit(&mut self) -> Task<Message> {
        #[cfg(windows)]
        if self.release.installing && !self.launch_prepared_release() {
            return Task::none();
        }
        stop_system_tray();
        iced::exit()
    }

    fn close_dialog(&mut self, after: DialogAfter) -> Task<Message> {
        let animate = self.motion_enabled();
        let Some(dialog) = self.dialog.as_mut().filter(|dialog| !dialog.is_closing()) else {
            return Task::none();
        };
        let now = Instant::now();
        self.last_anim_frame = Some(now);
        if perf_enabled() {
            self.pending_action_start = Some(("dialog_close", now));
        }
        if !animate {
            return self.finish_closed_dialog(after);
        }
        dialog.close(now, after);
        Task::none()
    }

    fn finish_closed_dialog(&mut self, after: DialogAfter) -> Task<Message> {
        let kind = self.dialog.take().map(|dialog| dialog.kind);
        if kind == Some(DialogKind::ThemeSelection) {
            self.theme_preview = None;
            self.sync_system_theme_icon();
        }
        if kind == Some(DialogKind::RoomSettings) && after != DialogAfter::RelayPrompt {
            self.room_settings = None;
        }
        let relay = if kind == Some(DialogKind::Relay) { self.relay_modal.take() } else { None };
        if kind == Some(DialogKind::Join) {
            self.join_input = Default::default();
            self.join_attempt = None;
            self.room_flow_error = None;
        }
        match after {
            DialogAfter::SaveRoomSettings => Task::none(),
            DialogAfter::RelayPrompt => {
                if self.room_settings.is_some() && let Some(room) = self.room_snap.relay_target() {
                    self.open_relay_modal(Some(room))
                } else { Task::none() }
            }
            DialogAfter::Open(DialogKind::RoomEnded) => {
                let lobby = self.handle_message(Message::SelectTab(NavTab::Play));
                Task::batch([lobby, self.open_dialog(DialogKind::RoomEnded)])
            }
            DialogAfter::Open(DialogKind::RoomSettings) if self.room_settings.is_none() => {
                self.sync_relay_preference()
            }
            DialogAfter::Open(kind) => self.open_dialog(kind),
            DialogAfter::ReadAnnouncement => self.record_announcement(),
            DialogAfter::ReturnToLobby => self.handle_message(Message::ReturnFromClosedRoom),
            DialogAfter::DisableReleaseFeed(announcement) => {
                self.set_release_policy(announcement, crate::release_channel::Policy::Off);
                Task::none()
            }
            DialogAfter::DownloadRelease => self.begin_release_download(),
            DialogAfter::DismissRelease => {
                self.dismiss_offer();
                Task::none()
            }
            DialogAfter::AcknowledgeStartupNotice => {
                self.config.startup_notice_acknowledged = true;
                self.persist_config();
                self.advance_onboarding(Instant::now())
            }
            DialogAfter::NicknameReady => Task::none(),
            DialogAfter::ThemeReady => self.enter_lobby(Instant::now()),
            DialogAfter::Dismiss => {
                self.close_room_id = None;
                self.exit_room = None;
                if matches!(self.onboarding, Scene::Main) && self.config.nickname.is_empty() {
                    return self.open_dialog(DialogKind::Nickname);
                }
                if self.active_tab == NavTab::Skins && !self.config.skin_notice_acknowledged {
                    return self.open_dialog(DialogKind::SkinNotice);
                }
                self.sync_relay_preference()
            }
            DialogAfter::AcknowledgeSkinNotice => {
                self.config.skin_notice_acknowledged = true;
                self.persist_config();
                self.handle_message(Message::Skin(skin_browser::SkinMessage::Enter))
            }
            DialogAfter::PortMap(allowed) => {
                if allowed {
                    self.config.port_mapping_authorized = true;
                    self.port_map_status_text = "已授权".into();
                    crate::net::set_port_map_authorization(true);
                    self.persist_config();
                    self.toasts
                        .push("已授权自动端口映射", ToastKind::Success, None);
                }
                Task::none()
            }
            DialogAfter::Exit => {
                let expected = self.exit_room.take().map(|(index, _)| index);
                self.exit_with_room(expected)
            }
            DialogAfter::RetryExit => self.flush_exit_config(),
            DialogAfter::DiscardExit => {
                self.config_store.stop();
                self.complete_exit()
            }
            DialogAfter::LeaveRoom(index) => self.leave_room(index),
            DialogAfter::CloseRoom => {
                let Some(id) = self.close_room_id.take() else {
                    return Task::none();
                };
                self.start_host_close(id)
            }
            DialogAfter::Create => {
                self.config.room_default_name = sanitize_room_name(&self.room_name_input);
                self.config.room_default_max_players = self.room_max_players;
                self.persist_config();
                self.start_create_room()
            }
            DialogAfter::Relay(allowed) => {
                let Some(relay) = relay.filter(|relay| !allowed || relay.is_ready()) else {
                    return Task::none();
                };
                let save = self.save_relay_choice(relay.room, allowed);
                if self.relay_return() == DialogAfter::Open(DialogKind::RoomSettings) {
                    Task::batch([save, self.open_dialog(DialogKind::RoomSettings)])
                } else { save }
            }
        }
    }

    fn relay_return(&self) -> DialogAfter {
        if self.room_settings.is_some() { DialogAfter::Open(DialogKind::RoomSettings) } else { DialogAfter::Dismiss }
    }

    fn minimum_room_capacity(&self) -> usize {
        self.room_snap.roster.as_ref().map_or(MIN_ROOM_CAPACITY, |roster| {
            (roster.members.len() + roster.pending.len()).clamp(MIN_ROOM_CAPACITY, MAX_ROOM_CAPACITY)
        })
    }

    fn save_room_settings(&mut self) -> Task<Message> {
        let minimum = self.minimum_room_capacity();
        let Some(editor) = self.room_settings.as_mut().filter(|editor| !editor.saving) else {
            return Task::none();
        };
        if !editor.hosting {
            return self.close_dialog(DialogAfter::Dismiss);
        }
        if let Some(error) = room_name_error(&editor.name) {
            editor.error = Some(error);
            return Task::none();
        }
        if editor.capacity < minimum {
            editor.error = Some("人数上限不能少于当前成员数");
            return Task::none();
        }
        editor.saving = true;
        editor.error = None;
        let room_id = editor.room_id.clone();
        let request_room = room_id.clone();
        let config = RoomConfig { name: editor.name.clone(), max_players: editor.capacity };
        Task::perform(async move {
            tokio::task::spawn_blocking(move || controller::update_room_config(&request_room, config))
                .await.unwrap_or(Err("房间设置保存失败"))
        }, move |result| Message::RoomSettingsSaved(room_id.clone(), result))
    }

    fn interrupt_relay_dialog(&mut self, after: DialogAfter) -> Task<Message> {
        if let Some(DialogPhase::Closing { after: pending, .. }) = self.dialog.as_mut().map(|dialog| &mut dialog.phase) {
            if !matches!(pending, DialogAfter::Open(DialogKind::Close | DialogKind::RoomEnded))
                || after == DialogAfter::Open(DialogKind::Close)
            {
                *pending = after;
            }
            return Task::none();
        }
        self.close_dialog(after)
    }

    fn sync_relay_preference(&mut self) -> Task<Message> {
        let Some(target) = self.room_snap.relay_target() else { return Task::none() };
        if self.relay_busy || self.relay_saving.is_some() || self.close_room_pending
            || self.exit_pending || self.room_start_pending || self.join_attempt.is_some()
        {
            return Task::none();
        }
        let session = target.1;
        if !self.config.relay_onboarding_done {
            if self.dialog.is_none() && self.relay_prompted_session != Some(session)
                && !self.onboarding.blocks_main() && controller::relay_session_current(session)
            {
                return self.open_relay_modal(Some(target));
            }
        } else if self.config.relay_preference_enabled && self.relay_auto_session != Some(session)
            && !self.room_snap.relay_allow && self.room_snap.relay_sync_state == "synced"
        {
            self.relay_auto_session = Some(session);
            return self.apply_current_room_relay(target, Some(true), Some(relay_budget::INITIAL_RATE));
        }
        Task::none()
    }

    fn save_relay_preference(&mut self, target: Option<(String, u64)>, allow: bool) -> Task<Message> {
        self.relay_saving = Some(allow);
        let save = self.config_store.save_now(self.config_for_save());
        Task::perform(save, move |result| Message::RelayPreferenceSaved(target.clone(), allow, result))
    }

    fn save_relay_choice(&mut self, target: Option<(String, u64)>, allow: bool) -> Task<Message> {
        if target != self.room_snap.relay_target() || self.relay_saving.is_some()
            || self.close_room_pending || self.exit_pending
            || target.as_ref().is_some_and(|(_, session)| !controller::relay_session_current(*session))
        {
            return Task::none();
        }
        self.save_relay_preference(target, allow)
    }

    fn apply_current_room_relay(&mut self, target: (String, u64), allow: Option<bool>, rate: Option<f64>) -> Task<Message> {
        let (room, session) = target;
        self.relay_busy = true;
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    controller::set_relay_policy(&room, session, allow, rate, allow == Some(true))
                        .map_err(|(code, status, detail)| (code, status.to_owned(), detail))
                }).await.unwrap_or_else(|_| Err((500, "internal".into(), "中继设置异常".into())))
            },
            move |result| Message::RelayPolicyDone(session, result),
        )
    }

    fn leave_room(&mut self, index: u32) -> Task<Message> {
        if self.close_room_pending {
            return Task::none();
        }
        self.close_room_pending = true;
        self.relay_sample = None;
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || controller::leave_desktop_room(index))
                    .await.unwrap_or(false)
            },
            Message::RoomCloseFinished,
        )
    }

    fn start_create_room(&mut self) -> Task<Message> {
        if self.room_start_pending || !self.room_entry_allowed() {
            return Task::none();
        }
        let Some(identity) = self.identity.clone() else {
            self.toasts
                .push("本机联机身份不可用", ToastKind::Error, None);
            return Task::none();
        };
        let config = RoomConfig {
            name: sanitize_room_name(&self.room_name_input),
            max_players: self.room_max_players,
        };
        if let Some(error) = room_name_error(&config.name) {
            self.toasts.push(error, ToastKind::Warning, None);
            return self.open_dialog(DialogKind::Create);
        }
        let nickname = self.config.nickname.clone();
        self.room_start_pending = true;
        Task::perform(
            async move {
                let _ = tokio::task::spawn_blocking(move || {
                    controller::set_secure_scanning(config, identity, nickname);
                })
                .await;
                tokio::task::spawn_blocking(poll_room_snapshot)
                    .await
                    .unwrap_or_default()
            },
            Message::HostScanStarted,
        )
    }

    fn start_join_room(&mut self, code: String) -> Task<Message> {
        let Some(room) = Room::from(&code) else {
            self.toasts
                .push("邀请码无效或已过期", ToastKind::Error, None);
            return Task::none();
        };
        let Some(identity) = self.identity.clone() else {
            self.toasts
                .push("本机联机身份不可用", ToastKind::Error, None);
            return Task::none();
        };
        let mut room = room;
        room.access = Some(controller::RoomAccess::Guest { code, identity });
        let nickname = self.config.nickname.clone();
        self.room_start_pending = true;
        self.room_flow_error = None;
        self.join_input.error = None;
        self.join_attempt = Some(JoinAttempt::default());
        self.join_generation += 1;
        let generation = self.join_generation;
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || controller::set_guesting(room, Some(nickname), Vec::new()))
                    .await.ok().flatten()
            },
            move |id| Message::JoinRoomStarted(generation, id),
        )
    }

    fn navigation_time(&self, now: Instant) -> Instant {
        #[cfg(feature = "ui-acceptance")]
        if let Some(frame) = self.capture_script.as_ref().and_then(|script| script.navigation_frame) {
            return frame;
        }
        now
    }

    fn dock_position(&self, now: Instant) -> Option<f32> {
        if let Some((started, from, to)) = self.dock_transition {
            let t = motion::progress(started, now, Duration::from_millis(210));
            return Some(from + (to - from) * motion::ease_out(t));
        }
        dock_index(self.active_tab)
    }

    #[cfg(feature = "ui-acceptance")]
    fn record_dialog_frame(&mut self, now: Instant) -> Task<Message> {
        let (Some(script), Some(dialog), Some(id)) =
            (&mut self.capture_script, &self.dialog, self.window_id)
        else {
            return Task::none();
        };
        if dialog.kind != DialogKind::Close {
            return Task::none();
        }
        let (marks, prefix, start, shift) = match dialog.phase {
            DialogPhase::Opening(start) => ([35, 95, 165], "open", start, 0),
            DialogPhase::Closing { started, .. } => ([28, 70, 115], "close", started, 3),
            _ => return Task::none(),
        };
        let elapsed = now.saturating_duration_since(start).as_millis();
        if let Some((index, _)) =
            marks.iter().enumerate().rev().find(|(i, mark)| {
                elapsed >= **mark && script.motion_markers & (1 << (i + shift)) == 0
            })
        {
            script.motion_markers |= (1 << (index + shift + 1)) - (1 << shift);
            let path = script
                .dir
                .join(format!("motion-{prefix}-{elapsed:03}ms.png"));
            return capture_frame(id, path);
        }
        Task::none()
    }

    #[cfg(feature = "ui-acceptance")]
    fn drive_capture_script(&mut self) -> Option<Task<Message>> {
        let id = self.window_id?;
        let intro_active = self.motion_enabled() && (self.intro_pending || self.intro_started.is_some());
        let script = self.capture_script.as_mut()?;
        let now = Instant::now();
        if script.navigation {
            let moving = self.page_transition.is_some() || self.dock_transition.is_some()
                || self.dock_icon_motion.is_some();
            if now < script.next_capture_at || intro_active
                || (moving && script.navigation_frame.is_none())
            {
                return None;
            }
            let dir = script.dir.clone();
            let step = script.step;
            script.step += 1;
            script.next_capture_at = now + Duration::from_millis(210);
            return Some(acceptance::navigation_step(self, id, &dir, step));
        }
        if script.room_settings {
            if now < script.next_capture_at || intro_active {
                return None;
            }
            let expected = match script.step % acceptance::ROOM_SETTINGS_STEPS {
                1..=4 | 6 | 7 | 10 => Some(DialogKind::RoomSettings),
                8 | 9 => Some(DialogKind::Relay),
                _ => None,
            };
            let open = self.dialog.as_ref().and_then(|dialog| {
                matches!(dialog.phase, DialogPhase::Open).then_some(dialog.kind)
            });
            let step_in_theme = script.step % acceptance::ROOM_SETTINGS_STEPS;
            let switching_to_about = step_in_theme == 14
                && (self.page_transition.is_some() || self.dock_transition.is_some() || self.log_menu.visible());
            let opening_log_menu = step_in_theme == 12 && (!self.log_menu.visible() || self.log_menu.moving());
            if expected != open || (expected.is_none() && self.dialog.is_some()) || switching_to_about || opening_log_menu {
                return None;
            }
            let dir = script.dir.clone();
            let step = script.step;
            script.step += 1;
            script.next_capture_at = now + Duration::from_millis(620);
            record_event("room_settings_capture_step", json!({ "step": step }));
            return Some(acceptance::room_settings_step(self, id, &dir, step));
        }
        if script.join_input {
            if now < script.next_capture_at || intro_active {
                return None;
            }
            let dir = script.dir.clone();
            let step = script.step;
            script.step += 1;
            script.next_capture_at = now + Duration::from_millis(400);
            return Some(acceptance::join_input_step(self, id, &dir, step));
        }
        if script.room_redesign {
            if now < script.next_capture_at || intro_active {
                return None;
            }
            let dir = script.dir.clone();
            let step = script.step;
            script.step += 1;
            script.next_capture_at = now + Duration::from_millis(680);
            return Some(acceptance::redesign_step(self, id, &dir, step));
        }
        if !std::mem::replace(&mut script.startup_recorded, true) {
            return Some(acceptance::sequence(id, &script.dir, "startup", 22, 53));
        }
        if now < script.next_capture_at || (script.step == 0 && intro_active) {
            return None;
        }
        let expected = match script.step {
            2 => Some(DialogKind::Create),
            5 => Some(DialogKind::Join),
            8 => Some(DialogKind::Relay),
            15 => Some(DialogKind::Close),
            _ => None,
        };
        if let Some(kind) = expected
            && !self.dialog.as_ref().is_some_and(|dialog| {
                dialog.kind == kind && matches!(dialog.phase, DialogPhase::Open)
            })
        {
            return None;
        }
        if script.step == 23 && self.skins.capture_items().1 < 3
            && self.started_at.elapsed() < Duration::from_secs(23)
        {
            return None;
        }
        script.next_capture_at = now + Duration::from_millis(650);
        let dir = script.dir.clone();
        let step = script.step;
        script.step += 1;
        let capture = |name: &str| Some(capture_frame(id, dir.join(name)));
        match step {
            0 => capture("01-home.png"),
            1 => Some(Task::batch([
                self.open_dialog(DialogKind::Create),
                acceptance::sequence(id, &dir, "create-open", 10, 45),
            ])),
            2 => capture("02-create-room.png"),
            3 | 6 | 9 | 16 => {
                let dismiss = self.handle_message(Message::DialogChoice(DialogAfter::Dismiss));
                Some(if step == 3 {
                    Task::batch([dismiss, acceptance::sequence(id, &dir, "create-close", 9, 45)])
                } else {
                    dismiss
                })
            }
            4 => Some(self.open_dialog(DialogKind::Join)),
            5 => capture("03-join-room.png"),
            7 => Some(self.open_relay_modal(Some(("acceptance".into(), u64::MAX)))),
            8 => capture("04-relay-modal.png"),
            10 => Some(self.handle_message(Message::SelectTab(NavTab::Settings))),
            11 => capture("05-settings.png"),
            12 => Some(self.handle_message(Message::SelectTab(NavTab::About))),
            13 => capture("06-about.png"),
            14 => Some(self.open_dialog(DialogKind::Close)),
            15 => capture("07-close.png"),
            17 => Some(self.handle_message(Message::SelectTab(NavTab::Settings))),
            18 => Some(Task::batch([
                self.handle_message(Message::SelectTheme(appearance::ThemePreset::Mulberry)),
                acceptance::sequence(id, &dir, "theme-mulberry", 11, 85),
            ])),
            19 => capture("08-theme-mulberry.png"),
            20 => Some(Task::batch([
                self.handle_message(Message::SelectTheme(appearance::ThemePreset::Moss)),
                acceptance::sequence(id, &dir, "theme-moss", 11, 85),
            ])),
            21 => capture("09-theme-moss.png"),
            22 => Some(self.handle_message(Message::SelectTab(NavTab::Skins))),
            23 => capture("10-skins.png"),
            24..=179 => {
                let (wait, task) = acceptance::step(self, id, &dir, step);
                if let Some(script) = &mut self.capture_script {
                    script.next_capture_at = now + Duration::from_millis(wait);
                }
                Some(task)
            }
            180 => {
                let backend = detect_render_backend();
                let report = format!(
                    "script_elapsed_ms={}\nrss_mb={:.2}\nbackdrop={:?}\nrender_backend={}\n",
                    self.started_at.elapsed().as_millis(),
                    current_rss_mb(),
                    self.backdrop_mode,
                    backend.summary(),
                );
                let _ = std::fs::write(dir.join("metrics.txt"), report);
                self.capture_script = None;
                Some(self.exit_program())
            }
            _ => None,
        }
    }

    /// Opt-in interaction and frame-time benchmark driver, active only with `TERRALINK_BENCH_SCRIPT`
    #[cfg(feature = "ui-acceptance")]
    fn drive_bench_script(&mut self) -> Option<Task<Message>> {
        let id = self.window_id?;
        let now = Instant::now();
        {
            let bench = self.bench_script.as_ref()?;
            if now < bench.next_at {
                return None;
            }
        }
        let step = self.bench_script.as_ref()?.step;
        match step {
            // Sample 2s of idle time to confirm zero wasted animation frames
            0 => {
                self.log_render_backend_once();
                if let Some(b) = &mut self.bench_script {
                    b.phase_frame_count = 0;
                    b.step = 1;
                    b.next_at = now + Duration::from_millis(2000);
                }
                record_event(
                    "bench_phase",
                    json!({ "phase": "idle_start", "rss_mb": current_rss_mb() }),
                );
                None
            }
            // End idle check and open the create-room modal
            1 => {
                let idle_frames = self
                    .bench_script
                    .as_ref()
                    .map_or(0, |b| b.phase_frame_count);
                record_event(
                    "bench_phase",
                    json!({ "phase": "idle_end", "anim_frames": idle_frames, "rss_mb": current_rss_mb() }),
                );
                if let Some(b) = &mut self.bench_script {
                    b.phase_frame_count = 0;
                    b.step = 2;
                    b.next_at = now + Duration::from_millis(450);
                }
                Some(self.open_dialog(DialogKind::Create))
            }
            // Click the player-limit stepper 20 times to confirm config writes never stall the UI
            2 => {
                if let Some(b) = &mut self.bench_script {
                    b.rapid_remaining = 20;
                    b.step = 3;
                    b.next_at = now;
                }
                record_event("bench_phase", json!({ "phase": "rapid_stepper_start" }));
                None
            }
            3 => {
                let rem = self.bench_script.as_ref()?.rapid_remaining;
                if rem == 0 {
                    record_event("bench_phase", json!({ "phase": "rapid_stepper_end" }));
                    if let Some(b) = &mut self.bench_script {
                        b.step = 4;
                        b.next_at = now + Duration::from_millis(120);
                    }
                    return None;
                }
                if let Some(b) = &mut self.bench_script {
                    b.rapid_remaining = rem - 1;
                    b.next_at = now + Duration::from_millis(16);
                }
                let delta = if rem % 2 == 0 { 1 } else { -1 };
                Some(self.handle_message(Message::AdjustRoomMaxPlayers(delta)))
            }
            // Close the create-room modal
            4 => {
                if let Some(b) = &mut self.bench_script {
                    b.step = 5;
                    b.next_at = now + Duration::from_millis(380);
                }
                Some(self.handle_message(Message::DialogChoice(DialogAfter::Dismiss)))
            }
            // Open the join-room modal
            5 => {
                if let Some(b) = &mut self.bench_script {
                    b.step = 6;
                    b.next_at = now + Duration::from_millis(420);
                }
                Some(self.open_dialog(DialogKind::Join))
            }
            // Close the join-room modal
            6 => {
                if let Some(b) = &mut self.bench_script {
                    b.step = 7;
                    b.next_at = now + Duration::from_millis(350);
                }
                Some(self.handle_message(Message::DialogChoice(DialogAfter::Dismiss)))
            }
            // Cycle Dock tabs (Home -> Settings -> About -> Home -> Settings -> Home)
            7 => {
                if let Some(b) = &mut self.bench_script {
                    b.step = 8;
                    b.next_at = now + Duration::from_millis(420);
                }
                Some(self.handle_message(Message::SelectTab(NavTab::Settings)))
            }
            8 => {
                if let Some(b) = &mut self.bench_script {
                    b.step = 9;
                    b.next_at = now + Duration::from_millis(420);
                }
                Some(self.handle_message(Message::SelectTab(NavTab::About)))
            }
            9 => {
                if let Some(b) = &mut self.bench_script {
                    b.step = 10;
                    b.next_at = now + Duration::from_millis(420);
                }
                Some(self.handle_message(Message::SelectTab(NavTab::Play)))
            }
            10 => {
                if let Some(b) = &mut self.bench_script {
                    b.step = 11;
                    b.next_at = now + Duration::from_millis(420);
                }
                Some(self.handle_message(Message::SelectTab(NavTab::Settings)))
            }
            11 => {
                if let Some(b) = &mut self.bench_script {
                    b.step = 12;
                    b.next_at = now + Duration::from_millis(420);
                }
                Some(self.handle_message(Message::SelectTab(NavTab::Play)))
            }
            // Resize window repeatedly to exercise layout and blur target rebuilds
            12 => {
                if let Some(b) = &mut self.bench_script {
                    b.step = 13;
                    b.next_at = now + Duration::from_millis(350);
                }
                Some(window::resize(id, iced::Size::new(1120.0, 740.0)))
            }
            13 => {
                if let Some(b) = &mut self.bench_script {
                    b.step = 14;
                    b.next_at = now + Duration::from_millis(350);
                }
                Some(window::resize(id, iced::Size::new(760.0, 540.0)))
            }
            14 => {
                if let Some(b) = &mut self.bench_script {
                    b.step = 15;
                    b.next_at = now + Duration::from_millis(350);
                }
                Some(window::resize(id, iced::Size::new(980.0, 650.0)))
            }
            // Exercise the quit confirmation modal without actually closing the window
            15 => {
                record_event(
                    "bench_phase",
                    json!({ "phase": "resize_end", "rss_mb": current_rss_mb() }),
                );
                if let Some(b) = &mut self.bench_script {
                    b.step = 16;
                    b.next_at = now + Duration::from_millis(450);
                }
                Some(self.open_dialog(DialogKind::Close))
            }
            16 => {
                if let Some(b) = &mut self.bench_script {
                    b.step = 17;
                    b.next_at = now + Duration::from_millis(450);
                }
                Some(self.handle_message(Message::DialogChoice(DialogAfter::Dismiss)))
            }
            17 => {
                if let Some(b) = &mut self.bench_script {
                    b.phase_frame_count = 0;
                    b.step = 18;
                    b.next_at = now + Duration::from_millis(2000);
                }
                record_event(
                    "bench_phase",
                    json!({
                        "phase": "exit_cancel_start",
                        "window_hidden": self.window_hidden,
                        "os_window_visible": main_window_visible(),
                        "rss_mb": current_rss_mb(),
                    }),
                );
                None
            }
            18 => {
                let hidden_frames = self
                    .bench_script
                    .as_ref()
                    .map_or(0, |b| b.phase_frame_count);
                record_event(
                    "bench_phase",
                    json!({
                        "phase": "exit_cancel_end",
                        "window_hidden": self.window_hidden,
                        "os_window_visible": main_window_visible(),
                        "anim_frames_after_cancel": hidden_frames,
                        "total_anim_frames": self.total_anim_frames,
                        "rss_mb": current_rss_mb(),
                    }),
                );
                self.bench_script = None;
                Some(self.exit_program())
            }
            _ => None,
        }
    }

    fn page_offsets(&self, now: Instant) -> [f32; NavTab::ALL.len()] {
        let active = dock_index(self.active_tab).unwrap_or_default() as usize;
        self.page_transition.as_ref().map_or_else(
            || std::array::from_fn(|index| match index.cmp(&active) {
                std::cmp::Ordering::Less => -1.0,
                std::cmp::Ordering::Equal => 0.0,
                std::cmp::Ordering::Greater => 1.0,
            }),
            |(start, offsets, distance)| {
                let progress = motion::ease_out(motion::progress(*start, now, PAGE_DURATION));
                offsets.map(|offset| offset - distance * progress)
            },
        )
    }

    fn view_pages(&self, now: Instant, focus: Option<&FocusRegions>) -> Element<'_, Message> {
        let positions = self.page_offsets(now);
        let mut pages = stack![Space::new(Length::Fill, Length::Fill)];
        for (tab, offset) in NavTab::ALL.into_iter().zip(positions) {
            if offset.abs() >= 1.0 {
                pages = pages.push(Space::new(Length::Fill, Length::Fill));
                continue;
            }
            let width = (self.window_width - 2.0 * TITLE_SIDE_INSET).max(1.0);
            let slide = iced::Vector::new(offset * width, 0.0);
            let content = match tab {
                NavTab::Play => self.view_play(focus),
                NavTab::Skins => container(
                    self.skins
                        .view(
                            self.window_width,
                            self.window_height,
                            self.motion_enabled(),
                            tab == self.active_tab && self.dialog.is_none() && self.window_focused && self.motion_enabled(),
                            self.visual().glass,
                        ),
                )
                .center_x(Length::Fill)
                .into(),
                NavTab::Settings => self.view_settings(slide),
                NavTab::About => self.view_about(),
            };
            let content = container(content).width(Length::Fill).height(Length::Fill);
            pages = pages.push(dialog::page_slide(content.into(), slide, tab != self.active_tab));
        }
        container(pages).width(Length::Fill).height(Length::Fill).clip(true).into()
    }

    fn keep_departing_room(&mut self) {
        self.departing_room = Some((self.room_snap.clone(), self.room_members.clone()));
    }

    fn start_host_close(&mut self, id: String) -> Task<Message> {
        self.keep_departing_room();
        self.host_close = Some(HostClose { id: id.clone(), error: None });
        self.closing_view_at = Some(Instant::now());
        self.kick_prompt = None;
        Task::perform(
            async move {
                let room_id = id.clone();
                let result = tokio::task::spawn_blocking(move || controller::close_desktop_room(&id))
                    .await
                    .unwrap_or(Err(controller::CloseRoomError::Interrupted));
                (room_id, result)
            },
            |(id, result)| Message::HostCloseFinished(id, result),
        )
    }

    fn view(&self) -> Element<'_, Message> {
        let visual = self.visual();
        let now = Instant::now();
        let intro = self.startup_progress(now);
        let dock_intro = intro.or_else(|| {
            self.first_dock_started
                .filter(|_| self.motion_enabled())
                .map(|start| 0.51 + 0.49 * motion::progress(start, now, FIRST_DOCK_DURATION))
        });
        let focus = (dock_intro.is_some()
            || matches!(&self.onboarding, Scene::Welcome(welcome) if welcome.entering()))
            .then(FocusRegions::default);
        let frame = self.navigation_time(now);
        let dock = floating_dock(
            self.active_tab,
            self.dock_position(frame),
            self.dock_keyboard_focus,
            visual,
            (self.window_width - 2.0 * TITLE_SIDE_INSET).max(1.0),
            self.onboarding.targets(),
            Message::ActivateTab,
            dock::DockMotion { intro: dock_intro, icon: self.dock_icon_motion, now: frame, enabled: self.motion_enabled() },
            focus.as_ref(),
        );
        let separate = self.onboarding.separate();
        let guiding = matches!(self.onboarding, Scene::Guide(_));
        let page = match &self.onboarding {
            Scene::Startup => Space::new(Length::Fill, Length::Fill).into(),
            Scene::Welcome(welcome) => welcome.view(visual, self.window_width, self.window_height, now, focus.as_ref()),
            _ => dialog::inert(self.view_pages(frame, focus.as_ref()), guiding || self.startup_locked()),
        };
        let dock = if separate {
            Space::new(0, 0).into()
        } else {
            let dock = if let Some(start) = self.first_dock_started {
                let progress = motion::ease_out(motion::progress(start, now, FIRST_DOCK_DURATION));
                dialog::slide_by(dock, iced::Vector::new(0.0, 24.0 * (1.0 - progress)))
            } else {
                dock
            };
            dialog::inert(dock, guiding || self.startup_locked() || dock_intro.is_some())
        };
        let main_layout = container(
            column![
                chrome::title_bar(intro, focus.as_ref(), visual, self.log_menu.position(), self.window_maximized,
                    self.logo_motion.map_or(0.0, |(start, from)| logo::separation(start, now, from))),
                container(page).width(Length::Fill).height(Length::Fill),
                container(
                    dock
                ).center_x(Length::Fill).padding(Padding { top: DOCK_TOP_PADDING, ..Padding::ZERO }),
            ]
            .spacing(MAIN_ROW_GAP),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(Padding {
            top: crate::platform::window_frame::TITLE_TOP_INSET,
            bottom: MAIN_BOTTOM_PADDING,
            right: TITLE_SIDE_INSET,
            left: TITLE_SIDE_INSET,
        });

        let modal = self.dialog.is_some() || self.exit_pending || self.exit_save_error.is_some();
        let main = dialog::inert(main_layout.into(), modal);
        let mut layers = stack![main];
        if let Some(island) = self.release_island(visual) { layers = layers.push(dialog::inert(island, true)); }
        if let Some(progress) = intro {
            layers = layers.push(dialog::inert(
                chrome::intro(progress, self.window_width, self.window_height, focus.as_ref(), visual.accent), true,
            ));
        }
        if let Some(focus) = focus {
            layers = layers.push(focus.overlay());
        }
        if self.log_menu.visible() {
            layers = layers.push(dialog::inert(self.log_menu.view(visual, self.window_width), modal));
        }

        if !modal && let Scene::Guide(guide) = &self.onboarding
            && let Some(overlay) = guide.view(
                iced::Size::new(self.window_width, self.window_height),
                visual,
                Instant::now(),
                self.motion_enabled(),
            )
        {
            layers = layers.push(overlay);
        }

        // Layer live GPU Gaussian blur and frosted scrim directly over the scene
        if let Some(dialog) = &self.dialog
            && !dialogs::room_form(dialog.kind)
        {
            let now = Instant::now();
            let progress = dialog.progress(now);
            let danger = matches!(dialog.kind, DialogKind::Close | DialogKind::RoomEnded
                | DialogKind::SkinNotice | DialogKind::DisableReleaseFeed(_));
            layers = layers.push(modal_glass_backdrop(progress, danger, visual.night));
            layers = layers.push(self.view_dialog_panel(dialog, now));
        }

        if let Some(panel) = self.view_room_flow(now) {
            layers = layers.push(panel);
        }

        if !self.onboarding.blocks_main() && !self.toasts.is_empty() {
            let toast_overlay = self.toasts.view(self.window_width, self.window_height, visual.accent, self.motion_enabled());
            layers = layers.push(dialog::inert(toast_overlay, modal));
        }

        ambient_backdrop(
            layers.width(Length::Fill).height(Length::Fill).into(),
            visual,
            true,
            self.motion_enabled(),
            modal || guiding,
            intro.map_or(1.0, |p| motion::smoothstep(p / 0.68)),
        )
    }
}

fn record_startup_phase(phase: &'static str) {
    if perf_enabled() {
        record_event("startup_phase", json!({ "phase": phase }));
    }
}

fn startup_key_blocked(held: &mut Vec<(Key, Location)>, event: &Event, locked: bool) -> bool {
    match event {
        Event::Keyboard(keyboard::Event::KeyPressed { key, location, .. }) => {
            let already_held = held.iter().any(|(k, l)| k == key && l == location);
            if locked && !already_held && matches!(
                key.as_ref(),
                Key::Named(Named::Tab | Named::ArrowLeft | Named::ArrowRight | Named::Enter | Named::Space)
                    | Key::Character("1" | "2" | "3" | "4")
            ) {
                held.push((key.clone(), *location));
            }
            locked || already_held
        }
        Event::Keyboard(keyboard::Event::KeyReleased { key, location, .. }) => {
            held.retain(|(k, l)| k != key || l != location);
            false
        }
        Event::Window(window::Event::Unfocused) => {
            held.clear();
            false
        }
        _ => false,
    }
}

fn roster_event_stream() -> impl iced::futures::Stream<Item = Message> {
    let changes = crate::room_controller::LOCAL_ROSTER_CHANGED.subscribe();
    iced::futures::stream::unfold(changes, |mut changes| async move {
        changes.changed().await.ok()?;
        Some((Message::RosterChanged, changes))
    })
}

fn tray_event_stream() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(8, |mut output| async move {
        let Some(mut rx) = take_tray_receiver() else {
            return;
        };
        while let Some(action) = rx.recv().await {
            if output.send(Message::Tray(action)).await.is_err() {
                break;
            }
        }
    })
}

#[cfg(feature = "ui-acceptance")]
fn capture_frame(id: window::Id, path: PathBuf) -> Task<Message> {
    window::screenshot(id).then(move |shot| {
        let path = path.clone();
        if perf_enabled() {
            record_event("screenshot", json!({
                "file": path.file_name().and_then(|name| name.to_str()),
                "scale": shot.scale_factor,
                "width": shot.size.width,
                "height": shot.size.height,
            }));
        }
        Task::future(async move {
            let _ = tokio::task::spawn_blocking(move || {
                image::save_buffer(
                    path,
                    &shot.bytes,
                    shot.size.width,
                    shot.size.height,
                    image::ColorType::Rgba8,
                )
            })
            .await;
        })
        .discard()
    })
}

fn focus_dialog_input(kind: DialogKind) -> Task<Message> {
    match kind {
        DialogKind::Create => text_input::focus(text_input::Id::new("room-name")),
        DialogKind::Nickname => text_input::focus(text_input::Id::new(settings::NICKNAME_FIELD)),
        _ => Task::none(),
    }
}

fn normalize_join_paste(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let mut code = String::with_capacity(9);
    for (index, ch) in raw.chars().enumerate() {
        if index == 1 && ch == '/' { continue; }
        if !ch.is_ascii_alphanumeric() || (index == 0 && !ch.is_ascii_alphabetic()) { return None; }
        if code.len() < 9 { code.push(ch.to_ascii_uppercase()); }
    }
    (code.len() == 9).then_some(code)
}

fn dock_index(tab: NavTab) -> Option<f32> {
    Some(tab as u8 as f32)
}

fn retarget_pages(mut offsets: [f32; NavTab::ALL.len()], current: usize, target: usize)
    -> [f32; NavTab::ALL.len()]
{
    if offsets[target].abs() < 1.0 {
        return offsets;
    }
    // A second redirect can arrive before the previous target has entered the viewport.
    let mut edge = current;
    let direction = if offsets[current] == 0.0 {
        (target as f32 - current as f32).signum()
    } else {
        offsets[current].signum()
    };
    for (index, &offset) in offsets.iter().enumerate() {
        if offset.abs() < 1.0 && (offsets[edge].abs() >= 1.0 || offset * direction > offsets[edge] * direction) {
            edge = index;
        }
    }
    let destination = offsets[edge] + direction;
    for offset in &mut offsets {
        if offset.abs() >= 1.0 {
            *offset = 4.0 * offset.signum();
        }
    }
    offsets[target] = destination;
    offsets
}

#[cfg(test)]
#[test]
fn page_transitions_keep_visible_positions_on_every_reverse() {
    for from in 0..4 {
        for to in (0..4).filter(|&to| to != from) {
            let resting = std::array::from_fn(|index| {
                if index == from { 0.0 } else { (index as f32 - from as f32).signum() }
            });
            let opened = retarget_pages(resting, from, to);
            let moving = opened.map(|offset| offset - opened[to] * 0.4);
            assert_eq!(retarget_pages(moving, to, from), moving);
            assert!(moving[from].abs() < 1.0 && moving[to].abs() < 1.0);
            for third in (0..4).filter(|&third| third != from && third != to) {
                let redirected = retarget_pages(moving, to, third);
                assert_eq!(redirected[from], moving[from]);
                assert_eq!(redirected[to], moving[to]);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn rapid_navigation_never_overlaps_or_leaves_a_gap() {
    let mut positions = [0.0, 1.0, 1.0, 1.0];
    let mut current = 0;
    for step in 0..100 {
        let target = (current + 1 + (step % 3)) % 4;
        let start = retarget_pages(positions, current, target);
        let sample = |progress: f32| start.map(|offset| offset - start[target] * progress);
        for frame in 0..=40 {
            let offsets = sample(motion::ease_out(frame as f32 / 40.0));
            let mut visible: Vec<_> = offsets.into_iter().filter(|x| x.abs() < 0.99999).collect();
            visible.sort_by(f32::total_cmp);
            match visible.as_slice() {
                [one] => assert!(one.abs() < 0.00002),
                [left, right] => assert!((right - left - 1.0).abs() < 0.00002),
                _ => panic!("unexpected page positions {offsets:?}"),
            }
            if frame == 40 {
                assert_eq!(offsets[target], 0.0);
                assert_eq!(visible.len(), 1);
            }
        }
        positions = sample([0.0, 0.24, 0.03, 0.67, 0.89][step % 5]);
        current = target;
    }
}

fn room_exception_message(kind: u64) -> &'static str {
    match kind {
        2 | 3 => "连接已断开",
        0 | 1 | 4 => "连接失败",
        6 => "房间拒绝加入或版本不兼容",
        7 => "房间已满",
        8 => "房间邀请码已过期",
        9 => "房间权限已结束",
        10 => "发现多个不同房主，已停止加入",
        11 => "房主身份与上次不一致，已停止加入",
        12 => "无法校验本机房主身份记录",
        13 => JoinError::RoomClosed.message(),
        _ => "房间连接异常",
    }
}

fn poll_room_snapshot() -> RoomStatusSnapshot {
    let st = controller::get_state();
    let net = controller::get_network_status(false);
    let state_name = st
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or("waiting")
        .to_string();
    let room_code = st
        .get("room")
        .and_then(|v| v.as_str())
        .or_else(|| net.get("room").and_then(|v| v.as_str()))
        .map(|s| s.to_string());
    let room_id = net
        .get("room_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let guest_url = st
        .get("url")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let exception_type = st.get("type").and_then(|v| v.as_u64());

    let roster: Option<Roster> = st
        .get("roster")
        .and_then(|r| serde_json::from_value(r.clone()).ok());
    let mut players = st
        .get("profiles")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p.get("name").and_then(|n| n.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default();

    if let Some(roster) = &roster {
        players = roster.members.iter().map(|m| m.name.clone()).collect();
    }
    let mut relay_link_busy = false;
    if let Some(tel) = net.get("telemetry") {
        if let Some(links) = tel.get("links").and_then(|v| v.as_array()) {
            relay_link_busy = links.iter().any(|link| {
                link.get("queued_packets")
                    .and_then(Value::as_u64)
                    .is_some_and(|value| value >= 32)
                    || link
                        .get("probe_loss_pct")
                        .and_then(Value::as_f64)
                        .is_some_and(|value| value >= 3.0)
                    || link
                        .get("jitter_ms")
                        .and_then(Value::as_f64)
                        .is_some_and(|value| value >= 28.0)
            });
        }
    }

    let relay_allow = net
        .pointer("/room_relay_auth/allow_relay")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let relay_sync_state = net
        .pointer("/room_relay_auth/sync_state")
        .and_then(|v| v.as_str())
        .unwrap_or("synced")
        .to_string();
    let relay_sync_warning = net
        .pointer("/room_relay_auth/sync_warning")
        .and_then(|v| v.as_str())
        .map(String::from);
    let relay_rate_mib_s = net
        .pointer("/room_relay_auth/rate_limit_mib_s")
        .and_then(|v| v.as_f64())
        .unwrap_or(4.0);

    let e2e_alert = net
        .pointer("/telemetry/e2e_status/alerts")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter().rev().find_map(|a| {
                let reason = a.get("reason").and_then(|v| v.as_str()).unwrap_or("");
                if reason.is_empty()
                    || reason.starts_with("trust_store_")
                    || reason == "local_identity_key_error"
                {
                    return None;
                }
                let exp = a
                    .get("expected_fingerprint")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let obs = a
                    .get("observed_fingerprint")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if exp.is_empty() || obs.is_empty() {
                    return None;
                }
                Some(E2eAlertView {
                    peer_id: a.get("peer_id").and_then(|v| v.as_u64()).map(|n| n as u32),
                    endpoint: a
                        .get("endpoint_hint")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(String::from),
                    expected_fp: exp.to_string(),
                    observed_fp: obs.to_string(),
                })
            })
        });

    let net_snap = crate::net::snapshot();
    RoomStatusSnapshot {
        state_name,
        lifecycle_id: st.get("lifecycle_id").and_then(Value::as_str).map(String::from),
        notifying_room: st.get("notifying").and_then(Value::as_bool).unwrap_or(false),
        releasing_room: st.get("releasing").and_then(Value::as_bool).unwrap_or(false),
        state_index: st.get("index").and_then(Value::as_u64).unwrap_or_default() as u32,
        attempt: st.get("attempt").and_then(Value::as_u64).map(|index| index as u32),
        state_generation: st.get("index").and_then(Value::as_u64).unwrap_or_default()
            .saturating_sub(st.get("profile_index").and_then(Value::as_u64).unwrap_or_default()) as u32,
        nickname_pending: st.get("nickname_pending").and_then(Value::as_bool).unwrap_or(false),
        room_code,
        room_id,
        relay_session: net.get("relay_session").and_then(Value::as_u64),
        relay_revision: net.pointer("/room_relay_auth/policy_revision").and_then(Value::as_u64).unwrap_or_default(),
        guest_url,
        players,
        relay_allow,
        relay_sync_state,
        relay_sync_warning,
        relay_rate_mib_s,
        relay_link_busy,
        e2e_alert,
        exception_type,
        roster,
        member_rtt_ms: st.get("member_rtt_ms").and_then(|samples| {
            serde_json::from_value(samples.clone()).ok()
        }).unwrap_or_default(),
        port_map_status_text: net_snap.port_map_status_label(),
        egress_status_text: net_snap.egress_status_label(),
        network_adapters: net_snap.adapters,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_target_requires_a_connected_room_and_uses_the_core_session() {
        let mut snapshot = RoomStatusSnapshot {
            room_id: Some("same-room".into()),
            relay_session: Some(1),
            ..Default::default()
        };
        for state in ["host-scanning", "host-starting", "guest-connecting", "guest-starting", "host-closing", "room-kicked", "exception"] {
            snapshot.state_name = state.into();
            assert_eq!(snapshot.relay_target(), None, "{state}");
        }
        snapshot.state_name = "host-ok".into();
        let first = snapshot.relay_target().unwrap();
        snapshot.state_name = "guest-ok".into();
        assert_eq!(snapshot.relay_target(), Some(first.clone()));
        snapshot.relay_session = Some(2);
        assert_ne!(snapshot.relay_target(), Some(first));
        snapshot.relay_session = None;
        assert_eq!(snapshot.relay_target(), None);
    }

    #[test]
    fn startup_shortcuts_held_through_unlock_require_a_fresh_press() {
        use keyboard::{Modifiers, key::{Code, Physical}};

        let mut held = Vec::new();
        for (key, code, modifiers) in [
            (Key::Named(Named::Enter), Code::Enter, Modifiers::empty()),
            (Key::Character("2".into()), Code::Digit2, Modifiers::CTRL),
        ] {
            let press = Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key.clone(),
                physical_key: Physical::Code(code),
                location: Location::Standard,
                modifiers,
                text: None,
            });
            let release = Event::Keyboard(keyboard::Event::KeyReleased {
                key,
                location: Location::Standard,
                modifiers,
            });
            assert!(startup_key_blocked(&mut held, &press, true));
            assert!(startup_key_blocked(&mut held, &press, false));
            assert!(!startup_key_blocked(&mut held, &release, false));
            assert!(!startup_key_blocked(&mut held, &press, false));
        }
        assert!(held.is_empty());
        assert!(!startup_key_blocked(
            &mut held,
            &Event::Window(window::Event::CloseRequested),
            true,
        ));
    }

    #[test]
    fn join_paste_normalization_covers_slashed_plain_and_dirty_buffers() {
        assert_eq!(normalize_join_paste("K/7M2X9A4P").as_deref(), Some("K7M2X9A4P"));
        assert_eq!(normalize_join_paste("k7m2x9a4p").as_deref(), Some("K7M2X9A4P"));
        assert_eq!(normalize_join_paste(" K / 7m2x9a4p "), None);
        assert_eq!(normalize_join_paste("K/7M2X9A4P123").as_deref(), Some("K7M2X9A4P"));
        // Reject malformed input up front
        assert_eq!(normalize_join_paste("123456789"), None);
        assert_eq!(normalize_join_paste("9/7M2X9A4P"), None);
        assert_eq!(normalize_join_paste(""), None);
        assert_eq!(normalize_join_paste("K/7M2X9A4P额外"), None);
    }

    #[test]
    fn typing_join_characters_keeps_cells_positional() {
        let mut input = super::join_input::JoinInput::default();
        let now = Instant::now();
        input.type_text("7k!7m", now, false);
        assert_eq!(input.character(0), Some('K'));
        assert_eq!(input.character(1), Some('7'));
        assert_eq!(input.character(2), Some('M'));
        input.move_focus(8, now, false);
        input.type_text("z", now, false);
        assert_eq!(input.character(8), Some('Z'));
    }

    #[test]
    fn join_failure_prefers_confirmed_closure_to_network_failure() {
        let attempt = JoinAttempt { controller_id: Some(7), cancelling: false };
        let mut snapshot = RoomStatusSnapshot {
            state_name: "exception".into(), attempt: Some(7), exception_type: Some(0),
            ..Default::default()
        };
        assert_eq!(attempt.failure(&snapshot), Some(JoinError::Other("连接失败")));
        snapshot.exception_type = Some(13);
        assert_eq!(attempt.failure(&snapshot), Some(JoinError::RoomClosed));

        snapshot.exception_type = Some(0);
        for state in ["room-closed", "room-game-ended"] {
            snapshot.state_name = state.into();
            assert_eq!(attempt.failure(&snapshot), Some(JoinError::RoomClosed));
        }
    }

    #[test]
    fn join_failure_is_scoped_to_the_attempt_and_cleared_by_editing() {
        let old = RoomStatusSnapshot {
            state_name: "room-closed".into(), attempt: Some(7), ..Default::default()
        };
        let original = JoinAttempt { controller_id: Some(7), cancelling: false };
        let retry = JoinAttempt { controller_id: Some(8), cancelling: false };
        assert_eq!(JoinAttempt::default().failure(&old), None);
        assert_eq!(JoinAttempt { cancelling: true, ..original }.failure(&old), None);
        assert_eq!(retry.failure(&old), None);

        let now = Instant::now();
        let mut input = join_input::JoinInput::default();
        input.error = original.failure(&old);
        input.fill("K7M2X9A4P", now, false);
        assert_eq!(input.error, None);
        let recent = RoomStatusSnapshot {
            state_name: "exception".into(), attempt: Some(8), exception_type: Some(99),
            ..Default::default()
        };
        input.error = retry.failure(&recent);
        assert_eq!(input.error, Some(JoinError::Other("连接失败")));
        input.selected = true;
        input.type_text("L", now, false);
        assert_eq!(input.error, None);
    }

    #[test]
    fn relay_modal_enforces_genuine_five_second_countdown() {
        let m = RelayModalState {
            opened_at: Instant::now(),
            room: Some(("test-room".into(), 1)),
        };
        assert!(!m.is_ready(), "countdown must block immediate confirmation");
        assert!(m.remaining_secs() <= 5 && m.remaining_secs() >= 4);

        let expired = RelayModalState {
            opened_at: Instant::now() - Duration::from_secs(6),
            room: Some(("test-room".into(), 1)),
        };
        assert!(expired.is_ready());
        assert_eq!(expired.remaining_secs(), 0);
    }

    #[test]
    fn ui_source_obeys_fix2_copy_tooltip_and_platform_guardrails() {
        let mod_prod = include_str!("mod.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap_or("");
        let all_ui = [
            mod_prod,
            include_str!("home.rs"),
            include_str!("dock.rs"),
            include_str!("dialog.rs"),
            include_str!("dialogs.rs"),
            include_str!("settings.rs"),
            include_str!("about.rs"),
        ];

        // Production UI code must not keep hover tooltips
        for src in &all_ui {
            assert!(
                !src.contains("widget::tooltip") && !src.contains("tooltip("),
                "hover tooltip must be completely removed in 0.4.6-fix2"
            );
        }

        // Home footer caption was removed and must stay absent
        assert!(
            !include_str!("home.rs").contains("先在 Minecraft 中对局域网开放，即可创建房间"),
            "home explanatory text must be deleted"
        );

        // Shared UI modules must not hardcode Windows font paths
        let win_font = concat!("msyh", ".ttc");
        for src in &all_ui {
            assert!(
                !src.contains(win_font),
                "Windows font paths must stay inside src/platform"
            );
        }

        // `view()` must never save config synchronously or lock relay preferences
        assert!(
            !include_str!("settings.rs").contains("get_relay_preferences"),
            "settings view() must read cached relay rate, never lock easytier prefs"
        );
        assert!(
            !mod_prod.contains(concat!("self.config.", "save(")),
            "UI thread must use async ConfigStore, never synchronous self.config.save"
        );

        // Opening a modal must not wait for a full-window screenshot
        let open_dialog_fn = mod_prod
            .split("fn open_dialog(")
            .nth(1)
            .and_then(|s| s.split("fn open_relay_modal(").next())
            .unwrap_or("");
        assert!(
            !open_dialog_fn.contains("screenshot"),
            "open_dialog must never wait on window::screenshot"
        );

        // Ensure banned promo copy does not sneak into UI strings
        for src in &all_ui {
            for banned in [
                "尚未加入房间",
                "分享给想一起玩的朋友",
                "让连接更加简单",
                "开启你的联机之旅",
                "请阅读以上内容后再确认",
                "本项目已开源",
            ] {
                assert!(!src.contains(banned), "forbidden UI phrase found: {banned}");
            }
        }
    }
}
