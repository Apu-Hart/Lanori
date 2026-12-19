#[cfg(not(target_os = "android"))]
use super::states::AppStateContainer;
use std::sync::mpsc;
use crate::controller::states::AppState;
use crate::controller::{scaffolding, ConnectionDifficulty, ExceptionType, Room};
use crate::scaffolding::profile::Profile;
use crate::mc::scanning::{HostSearch, MinecraftScanner};
use crate::MOTD;
use serde::Serialize;
use serde::ser::SerializeSeq;
use serde::Serializer;
use serde_json::{json, Value};
use std::thread;
use std::time::{Duration, SystemTime};
use crate::easytier::publics::fetch_public_nodes;
#[cfg(not(target_os = "android"))]
use crate::easytier::{parse_core_relay_state, rate_matches, RelayObservation};

pub fn get_state() -> Value {
    let state = AppState::acquire();
    let (index, sharing_index) = state.index();

    match state.as_ref() {
        AppState::Waiting => {
            json!({"state": "waiting", "index": index})
        }

        #[cfg(not(target_os = "android"))]
        AppState::HostClosing { notifying, releasing } => json!({
            "state": "host-closing", "index": index, "notifying": notifying, "releasing": releasing,
        }),
        #[cfg(not(target_os = "android"))]
        AppState::RoomClosed { room_id, reason } => {
            use crate::secure_room::RoomNotice;
            let name = match reason {
                RoomNotice::Closed => "room-closed",
                RoomNotice::Kicked => "room-kicked",
                RoomNotice::GameEnded => "room-game-ended",
            };
            json!({"state": name, "index": index, "lifecycle_id": room_id, "attempt": state.attempt()})
        },

        AppState::HostScanning { .. } => {
            json!({"state": "host-scanning", "index": index, "attempt": state.attempt()})
        }
        AppState::HostStarting { room, .. } => {
            json!({"state": "host-starting", "index": index, "attempt": state.attempt(), "room": room.code})
        }
        AppState::HostOk { room, profiles, .. } => {
            struct Holder<'a>(&'a Vec<(SystemTime, Profile)>);
            impl<'a> Serialize for Holder<'a> {
                fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
                where
                    S: Serializer,
                {
                    let mut sequence = serializer.serialize_seq(Some(self.0.len()))?;
                    for (_, profile) in self.0 {
                        sequence.serialize_element(profile)?;
                    }
                    sequence.end()
                }
            }

            #[cfg(not(target_os = "android"))]
            if let AppState::HostOk { secure: Some(host), room, .. } = state.as_ref() {
                return json!({"state": "host-ok", "index": index,
                    "room": room.code, "lifecycle_id": host.authority.room_id, "profile_index": sharing_index,
                    "roster": host.authority.roster(None, None),
                    "member_rtt_ms": host.authority.member_rtt_ms()});
            }
            json!({"state": "host-ok", "index": index, "room": room.code, "profile_index": sharing_index, "profiles": Holder(profiles)})
        }

        AppState::GuestConnecting { room, .. } => {
            json!({"state": "guest-connecting", "index": index, "attempt": state.attempt(), "room": room.code})
        }
        AppState::GuestStarting { room, difficulty, .. } => {
            json!({"state": "guest-starting", "index": index, "attempt": state.attempt(), "room": room.code, "difficulty": match difficulty {
                ConnectionDifficulty::Unknown => "UNKNOWN",
                ConnectionDifficulty::Easiest => "EASIEST",
                ConnectionDifficulty::Simple => "SIMPLE",
                ConnectionDifficulty::Medium => "MEDIUM",
                ConnectionDifficulty::Tough => "TOUGH",
            }})
        }
        AppState::GuestOk { server, profiles, .. } => {
            let url = if server.port == 25565 {
                "127.0.0.1".into()
            } else {
                format!("127.0.0.1:{}", server.port)
            };

            #[cfg(not(target_os = "android"))]
            if let AppState::GuestOk { secure: Some(guest), .. } = state.as_ref() {
                return json!({"state": "guest-ok", "index": index, "url": url,
                    "profile_index": sharing_index, "attempt": state.attempt(), "roster": guest.roster,
                    "nickname_pending": guest.nickname_update.is_some(), "member_rtt_ms": guest.member_rtt_ms()});
            }
            json!({"state": "guest-ok", "index": index, "url": url, "profile_index": sharing_index, "profiles": profiles})
        }
        AppState::Exception { kind, .. } => json!({
            "state": "exception",
            "index": index,
            "attempt": state.attempt(),
            "type": match kind {
                ExceptionType::PingHostFail => 0,
                ExceptionType::PingHostRst => 1,
                ExceptionType::GuestEasytierCrash => 2,
                ExceptionType::HostEasytierCrash => 3,
                ExceptionType::PingServerRst => 4,
                ExceptionType::ScaffoldingInvalidResponse => 5,
                #[cfg(not(target_os = "android"))]
                ExceptionType::RoomAdmissionDenied => 6,
                #[cfg(not(target_os = "android"))]
                ExceptionType::RoomFull => 7,
                #[cfg(not(target_os = "android"))]
                ExceptionType::RoomInvitationExpired => 8,
                #[cfg(not(target_os = "android"))]
                ExceptionType::RoomAccessRevoked => 9,
                #[cfg(not(target_os = "android"))]
                ExceptionType::RoomHostAmbiguous => 10,
                #[cfg(not(target_os = "android"))]
                ExceptionType::RoomHostIdentityChanged => 11,
                #[cfg(not(target_os = "android"))]
                ExceptionType::RoomHostTrustStoreUnavailable => 12,
                #[cfg(not(target_os = "android"))]
                ExceptionType::RoomClosedDuringJoin => 13,
            }
        }),
    }
}

pub fn set_waiting() {
    logging!("Core", "Setting to state WAITING.");

    let state = AppState::acquire();
    if matches!(state.as_ref(), AppState::Waiting) {
        return;
    }
    state.set(AppState::Waiting);
}

#[cfg(not(target_os = "android"))]
#[derive(Debug, Clone, Copy)]
pub enum CloseRoomError {
    Busy,
    RoomChanged,
    Interrupted,
}

#[cfg(not(target_os = "android"))]
pub fn close_desktop_room(expected_id: &str) -> Result<(), CloseRoomError> {
    let state = AppState::try_acquire_for(Duration::from_millis(700))
        .ok_or(CloseRoomError::Busy)?;
    if !matches!(state.as_ref(), AppState::HostOk { secure: Some(host), .. }
        if host.authority.room_id == expected_id)
    {
        return Err(CloseRoomError::RoomChanged);
    }
    if close_host_room(state, false) {
        Ok(())
    } else {
        Err(CloseRoomError::Interrupted)
    }
}

#[cfg(not(target_os = "android"))]
pub(crate) fn close_room_after_game(expected_id: &str) -> bool {
    let state = AppState::acquire();
    let AppState::HostOk { secure: Some(host), .. } = state.as_ref() else {
        return false;
    };
    if host.authority.room_id != expected_id {
        return false;
    }
    close_host_room(state, true)
}

#[cfg(not(target_os = "android"))]
fn close_host_room(state: AppStateContainer, ended_game: bool) -> bool {
    let AppState::HostOk { secure: Some(host), .. } = state.as_ref() else {
        return false;
    };
    let notifying = if ended_game {
        logging!("Room", "Game listener ended; closing the room");
        host.authority.close_after_game()
    } else {
        logging!("Room", "Host closed the room");
        host.authority.close_with_notice()
    };
    host.set_game(None);
    let mut previous = None;
    let capture = state.replace(|old| {
        previous = Some(old);
        AppState::HostClosing { notifying, releasing: !notifying }
    });
    if notifying {
        // Keep EasyTier and the authenticated listener alive for notice delivery
        thread::sleep(crate::secure_room::CLOSE_NOTICE_GRACE);
    }
    if let Some(mut state) = capture.try_capture() {
        if let AppState::HostClosing { releasing, .. } = state.as_mut_ref() {
            *releasing = true;
        }
    }
    drop(previous);
    let Some(state) = capture.try_capture() else {
        return false;
    };
    state.set(AppState::Waiting);
    true
}

#[cfg(not(target_os = "android"))]
pub fn acknowledge_room_close(expected_id: &str) -> bool {
    let state = AppState::acquire();
    if !matches!(state.as_ref(), AppState::RoomClosed { room_id, .. } if room_id == expected_id) {
        return false;
    }
    state.set(AppState::Waiting);
    true
}

#[cfg(not(target_os = "android"))]
pub fn leave_desktop_room(expected_index: u32) -> bool {
    let state = AppState::acquire();
    if state.index().0 - state.index().1 != expected_index || matches!(
        state.as_ref(), AppState::Waiting | AppState::HostClosing { .. }
            | AppState::RoomClosed { .. } | AppState::HostOk { secure: Some(_), .. }
    ) {
        return false;
    }
    let old = state.take_room();
    if let AppState::GuestOk { secure: Some(guest), .. } = &old {
        guest.notify_leave();
    }
    drop(old);
    true
}

#[cfg(not(target_os = "android"))]
pub fn cancel_desktop_room_start(expected_attempt: u32) -> bool {
    let state = AppState::acquire();
    if state.attempt() != expected_attempt {
        return false;
    }
    match state.as_ref() {
        AppState::HostOk { secure: Some(_), .. } => close_host_room(state, false),
        AppState::GuestOk { secure: Some(_), .. } => {
            let old = state.take_room();
            if let AppState::GuestOk { secure: Some(guest), .. } = &old {
                guest.notify_leave();
            }
            true
        }
        AppState::HostScanning { .. } | AppState::HostStarting { .. }
        | AppState::GuestConnecting { .. } | AppState::GuestStarting { .. }
        | AppState::RoomClosed { .. } | AppState::Exception { .. } => {
            drop(state.take_room());
            true
        }
        _ => false,
    }
}

#[cfg(not(target_os = "android"))]
pub fn shutdown_desktop_room() {
    shutdown_desktop_room_at(None);
}

#[cfg(not(target_os = "android"))]
pub fn shutdown_desktop_room_at(expected: Option<u32>) -> bool {
    if let Some(state) = AppState::try_acquire_for(Duration::from_millis(700)) {
        if expected.is_some_and(|index| state.index().0 - state.index().1 != index) {
            return false;
        }
        if matches!(state.as_ref(), AppState::Waiting) {
            return true;
        }
        if matches!(state.as_ref(), AppState::HostOk { secure: Some(_), .. }) {
            return close_host_room(state, false);
        }
        if matches!(state.as_ref(), AppState::HostClosing { .. }) {
            drop(state);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if let Some(state) = AppState::try_acquire_for(Duration::from_millis(80)) {
                    match state.as_ref() {
                        AppState::Waiting => return true,
                        AppState::HostClosing { .. } => {}
                        _ => return false,
                    }
                }
                thread::sleep(Duration::from_millis(30));
            }
            return false;
        }
        let old = state.take_room();
        if let AppState::GuestOk { secure: Some(guest), .. } = &old {
            guest.notify_leave();
        }
        drop(old);
        return true;
    }
    false
}

pub fn set_scanning(room: Option<String>, player: Option<String>, public_nodes: Vec<String>) {
    start_scanning(room.and_then(|room| Room::from(&room)), player, public_nodes);
}

#[cfg(not(target_os = "android"))]
pub fn set_secure_scanning(config: crate::room_controller::RoomConfig, identity: crate::identity::LocalIdentity, player: String) {
    if crate::room_controller::room_name_error(&config.name).is_some()
        || !(crate::room_controller::MIN_ROOM_CAPACITY..=crate::room_controller::MAX_ROOM_CAPACITY).contains(&config.max_players)
    {
        return;
    }
    let mut room = Room::create();
    room.access = Some(crate::controller::RoomAccess::Host { config, identity });
    start_scanning(Some(room), Some(player), Vec::new());
}

#[cfg(not(target_os = "android"))]
pub fn kick_room_member(expected_room: &str, player: &str) -> Result<(), &'static str> {
    let state = AppState::acquire();
    let AppState::HostOk { secure: Some(host), .. } = state.as_ref() else {
        return Err("当前已不是房主或房间已关闭");
    };
    if host.authority.room_id != expected_room {
        return Err("房间已切换");
    }
    host.authority.kick(player).then_some(()).ok_or("该成员已不在房间")
}

#[cfg(not(target_os = "android"))]
pub(crate) fn update_room_config(room_id: &str, config: crate::room_controller::RoomConfig)
    -> Result<(u32, crate::room_controller::Roster), &'static str>
{
    let mut state = AppState::acquire().into_slow();
    let AppState::HostOk { secure: Some(host), .. } = state.as_ref() else {
        return Err("只有房主可以修改房间设置");
    };
    if host.authority.room_id != room_id {
        return Err("房间已切换");
    }
    let roster = host.authority.update_config(config)?;
    state.increase_shared();
    Ok((state.index().0, roster))
}

#[cfg(not(target_os = "android"))]
pub(crate) fn update_room_nickname(generation: u32, name: String) -> Option<u32> {
    let mut state = AppState::acquire().into_slow();
    let (index, sharing) = state.index();
    if index - sharing != generation || !crate::identity::valid_nickname(&name) {
        return None;
    }
    match state.as_mut_ref() {
        AppState::HostOk { secure: Some(host), .. } => host.authority.rename_host(&name),
        AppState::GuestOk { secure: Some(guest), .. }
            if guest.roster.as_ref().is_some_and(|roster| roster.nickname_updates) =>
        {
            guest.nickname_update = Some(name);
            if let Some(wake) = &guest.roster_wake {
                let _ = wake.try_send(());
            }
        }
        _ => return None,
    }
    state.increase_shared();
    Some(state.index().0)
}

fn can_start_room(state: &AppState) -> bool {
    matches!(state, AppState::Waiting)
        || (cfg!(not(target_os = "android")) && matches!(state, AppState::Exception { .. }))
}

fn start_scanning(room: Option<Room>, player: Option<String>, public_nodes: Vec<String>) {
    let capture = {
        let state = AppState::acquire();
        if !can_start_room(state.as_ref()) {
            return;
        }

        state.set(AppState::HostScanning {
            scanner: MinecraftScanner::create(|motd| {
                #[cfg(not(target_os = "android"))]
                if crate::mc::lan::is_proxy_motd(motd) {
                    return false;
                }
                motd != MOTD && motd != "§6§l双击进入 TerraLink 联机大厅（请保持 TerraLink 运行）"
            }),
        })
    };
    logging!("Core", "Setting to state SCANNING.");

    thread::spawn(move || {
        let room = room.unwrap_or_else(Room::create);

        let (sender, receiver) = mpsc::channel();
        let room2 = room.clone();
        thread::spawn(move || {
            // EasyTier Uptime is undergoing DDOS attack, so it's crucial to perform a prefetch logic.
            let _ = sender.send(fetch_public_nodes(&room2, public_nodes));
        });

        let mut search = HostSearch::default();
        let (game, capture, scanner) = loop {
            thread::sleep(Duration::from_millis(750));
            let announcements = {
                let Some(state) = capture.try_capture() else { return };
                let AppState::HostScanning { scanner } = state.as_ref() else { return };
                scanner.announcements()
            };
            let Some(game) = search.find(&announcements, None) else { continue };
            let port = game.port();
            let Some(state) = capture.try_capture() else { return };
            let mut scanner = None;
            let capture = state.replace(|previous| {
                let AppState::HostScanning { scanner: current } = previous else { unreachable!() };
                scanner = Some(current);
                AppState::HostStarting { room: room.clone(), port }
            });
            logging!("LAN", "Host game detected on port {port}");
            break (game, capture, scanner.unwrap());
        };

        if let Ok(public_servers) = receiver.recv() {
            if capture.can_capture() {
                scaffolding::start_host(room, game, player, capture, public_servers, scanner);
            }
        }
    });
}

pub fn set_guesting(room: Room, player: Option<String>, public_nodes: Vec<String>) -> Option<u32> {
    let capture = {
        let state = AppState::acquire();
        if !can_start_room(state.as_ref()) {
            return None;
        }
        state.set(AppState::GuestConnecting { room: room.clone() })
    };
    let attempt = capture.index();
    logging!("Core", "Joining room");
    thread::spawn(move || {
        let public_nodes = fetch_public_nodes(&room, public_nodes);
        scaffolding::start_guest(room, player, capture, public_nodes)
    });

    Some(attempt)
}

#[cfg(not(target_os = "android"))]
struct ActiveNetworkHandle {
    cli: std::path::PathBuf,
    rpc: u16,
    session_seq: u64,
    session_alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
    room_id: String,
    room_network: String,
    relay_policy_coord: std::sync::Arc<parking_lot::Mutex<()>>,
    relay_auth: std::sync::Arc<parking_lot::Mutex<crate::easytier::RoomRelayAuth>>,
    telemetry: std::sync::Arc<parking_lot::Mutex<crate::easytier::NetworkTelemetry>>,
}

#[cfg(not(target_os = "android"))]
fn snapshot_active_network() -> (&'static str, Option<String>, Option<ActiveNetworkHandle>) {
    let state = AppState::acquire();
    active_network(state.as_ref())
}

#[cfg(not(target_os = "android"))]
fn active_network(state: &AppState) -> (&'static str, Option<String>, Option<ActiveNetworkHandle>) {
    let capture = |easytier: &crate::easytier::EasyTier| {
        let (cli, rpc, room_network) = easytier.rpc_endpoint();
        ActiveNetworkHandle {
            cli,
            rpc,
            session_seq: easytier.session_seq(),
            session_alive: easytier.session_alive_handle(),
            room_id: easytier.room_id(),
            room_network,
            relay_policy_coord: easytier.relay_policy_coord_handle(),
            relay_auth: easytier.relay_auth_handle(),
            telemetry: easytier.telemetry_handle(),
        }
    };
    match state {
        AppState::Waiting => ("waiting", None, None),
        AppState::HostClosing { .. } => ("host-closing", None, None),
        AppState::RoomClosed { .. } => ("room-closed", None, None),
        AppState::HostScanning { .. } => ("host-scanning", None, None),
        AppState::HostStarting { room, .. } => ("host-starting", Some(room.code.clone()), None),
        AppState::HostOk { room, easytier, .. } => {
            ("host-ok", Some(room.code.clone()), Some(capture(easytier)))
        }
        AppState::GuestConnecting { room, .. } => ("guest-connecting", Some(room.code.clone()), None),
        AppState::GuestStarting { room, easytier, .. } => {
            ("guest-starting", Some(room.code.clone()), Some(capture(easytier)))
        }
        AppState::GuestOk { room, easytier, .. } => {
            ("guest-ok", Some(room.code.clone()), Some(capture(easytier)))
        }
        AppState::Exception { .. } => ("exception", None, None),
    }
}

#[cfg(not(target_os = "android"))]
fn is_session_still_current(
    session_seq: u64,
    session_alive: &std::sync::atomic::AtomicBool,
) -> bool {
    let state = AppState::acquire();
    matches_active_session(state.as_ref(), session_seq, session_alive)
}

#[cfg(not(target_os = "android"))]
fn matches_active_session(
    state: &AppState,
    session_seq: u64,
    session_alive: &std::sync::atomic::AtomicBool,
) -> bool {
    if !session_alive.load(std::sync::atomic::Ordering::SeqCst) {
        return false;
    }
    match state {
        AppState::HostOk { easytier, .. }
        | AppState::GuestStarting { easytier, .. }
        | AppState::GuestOk { easytier, .. } => easytier.session_seq() == session_seq && easytier.is_alive(),
        _ => false,
    }
}

#[cfg(not(target_os = "android"))]
pub fn apply_egress_policy_live(bind_interface: Option<&str>) -> Result<Option<String>, String> {
    let (_, _, active) = snapshot_active_network();
    let Some(net) = active else {
        return Ok(None);
    };
    if !net.session_alive.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(None);
    }
    let val = crate::easytier::apply_egress_policy_rpc(
        &net.cli,
        net.rpc,
        &net.room_network,
        bind_interface,
    )?;
    let applied_iface = val
        .get("interface_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| "系统默认".to_string());
    Ok(Some(applied_iface))
}

#[cfg(target_os = "android")]
pub fn apply_egress_policy_live(_bind_interface: Option<&str>) -> Result<Option<String>, String> {
    Ok(None)
}

#[cfg(not(target_os = "android"))]
pub fn get_network_status(refresh: bool) -> Value {
    let (_, _, active) = snapshot_active_network();
    let mut refreshed_session = None;
    let mut relay_refresh = "not_requested";
    if let Some(net) = active.as_ref() {
        let needs_live = refresh || {
            let snap = net.telemetry.lock();
            snap.relay_runtime.is_none() && snap.e2e_status.is_none()
        };
        if needs_live {
            let observation = RelayObservation::begin(&net.relay_policy_coord, &net.relay_auth, &net.telemetry);
            let live = observation.map(|_| {
                crate::easytier::query_relay_status_live_strict(&net.cli, net.rpc, &net.room_network)
            });
            relay_refresh = "superseded";
            if let (Some(observation), Some(live)) = (observation, live)
                && let Some(_coord) = net.relay_policy_coord.try_lock()
            {
                let state = AppState::acquire();
                relay_refresh = complete_relay_refresh(state.as_ref(), net, observation, live.as_ref().ok());
                refreshed_session = Some((net.session_seq, observation));
            }
            refresh_e2e_telemetry(net);
        }
    }

    let prefs = crate::easytier::get_relay_preferences();
    let state = AppState::acquire();
    let (state_name, room_code, active) = active_network(state.as_ref());
    if let Some(net) = active {
        let room_auth = net.relay_auth.lock().clone();
        let telemetry = net.telemetry.lock().clone();
        if relay_refresh != "not_requested"
            && !refreshed_session.is_some_and(|(session, observation)| {
                session == net.session_seq
                    && matches_active_session(state.as_ref(), session, &net.session_alive)
                    && observation.is_current(&room_auth, &telemetry)
            })
        {
            relay_refresh = "superseded";
        }
        drop(state);
        json!({
            "active": true,
            "state": state_name,
            "room": room_code,
            "room_id": net.room_id,
            "relay_session": net.session_seq,
            "preferences": prefs,
            "room_relay_auth": room_auth,
            "relay_refresh": relay_refresh,
            "telemetry": telemetry,
        })
    } else {
        drop(state);
        json!({
            "active": false,
            "state": state_name,
            "room": room_code,
            "room_id": Value::Null,
            "preferences": prefs,
            "room_relay_auth": Value::Null,
            "relay_refresh": "not_requested",
            "telemetry": Value::Null,
        })
    }
}

#[cfg(not(target_os = "android"))]
fn complete_relay_refresh(
    state: &AppState,
    net: &ActiveNetworkHandle,
    observation: RelayObservation,
    status: Option<&Value>,
) -> &'static str {
    if !matches_active_session(state, net.session_seq, &net.session_alive) {
        return "superseded";
    }
    reconcile_relay_refresh(
        observation,
        &mut net.relay_auth.lock(),
        &mut net.telemetry.lock(),
        status,
        &net.room_network,
    )
}

#[cfg(not(target_os = "android"))]
fn reconcile_relay_refresh(
    observation: RelayObservation,
    auth: &mut crate::easytier::RoomRelayAuth,
    telemetry: &mut crate::easytier::NetworkTelemetry,
    live: Option<&Value>,
    room: &str,
) -> &'static str {
    let parsed = live.and_then(|status| parse_core_relay_state(status, room));
    if !observation.record(auth, telemetry, live.filter(|_| parsed.is_some())) {
        return "superseded";
    }
    let Some((allow, rate)) = parsed else { return "failed"; };
    reconcile_observed_policy(auth, allow, rate);
    "confirmed"
}

#[cfg(not(target_os = "android"))]
fn reconcile_observed_policy(auth: &mut crate::easytier::RoomRelayAuth, allow: bool, rate: f64) {
    use crate::easytier::RelaySyncState;
    if allow && (!auth.consented || !auth.allow_relay) {
        auth.sync_state = RelaySyncState::Uncertain;
        auth.sync_warning = Some("内核仍在转发，请关闭联机互助或退出房间".into());
        return;
    }
    auth.allow_relay = allow;
    auth.rate_limit_mib_s = rate;
    if auth.sync_state != RelaySyncState::SafeStopped {
        auth.sync_state = RelaySyncState::Synced;
        auth.sync_warning = None;
    }
}

#[cfg(not(target_os = "android"))]
fn refresh_e2e_telemetry(net: &ActiveNetworkHandle) {
    if let Ok(e2e) = crate::easytier::query_e2e_status_live_strict(&net.cli, net.rpc) {
        let state = AppState::acquire();
        if matches_active_session(state.as_ref(), net.session_seq, &net.session_alive) {
            net.telemetry.lock().e2e_status = Some(e2e);
        }
    }
}

#[cfg(not(target_os = "android"))]
struct RoomRelayTxOutcome {
    preferences: crate::easytier::RelayPreferences,
    room_relay_auth: Option<crate::easytier::RoomRelayAuth>,
    applied_live: bool,
    reconciled_after_timeout: bool,
    relay_runtime: Value,
}

/// Serialize relay policy and bandwidth updates per room session without holding `AppState::GLOBAL_STATE` or `RoomRelayAuth` across RPC or disk I/O
///
/// Acyclic lock order:
///   `relay_policy_coord` -> brief `is_still_active()` (`GLOBAL_STATE`) -> brief `room_auth` -> brief `telemetry` -> `RELAY_PREFS`
/// `EasyTier::drop()` sets `session_alive = false` lock-free and never takes `relay_policy_coord`
#[cfg(not(target_os = "android"))]
fn execute_room_relay_transaction<FActive, FGetPrefs, FRpc, FQuery, FPersist>(
    coord: Option<&parking_lot::Mutex<()>>,
    room_auth_lock: Option<&parking_lot::Mutex<crate::easytier::RoomRelayAuth>>,
    telemetry_lock: Option<&parking_lot::Mutex<crate::easytier::NetworkTelemetry>>,
    expected_room_network: &str,
    mut is_still_active: FActive,
    room_id: Option<&str>,
    allow: Option<bool>,
    rate_mib_s: Option<f64>,
    confirm: bool,
    mut get_prefs: FGetPrefs,
    mut apply_rpc: FRpc,
    mut query_status: FQuery,
    mut persist_rate: FPersist,
) -> Result<RoomRelayTxOutcome, (u16, &'static str, String)>
where
    FActive: FnMut() -> bool,
    FGetPrefs: FnMut() -> crate::easytier::RelayPreferences,
    FRpc: FnMut(bool, f64) -> crate::easytier::RelayRpcOutcome,
    FQuery: FnMut() -> Result<Value, crate::easytier::LiveQueryError>,
    FPersist: FnMut(f64) -> Result<crate::easytier::RelayPreferences, String>,
{
    use crate::easytier::{RelayRpcOutcome, RelaySyncState};

    // Validate bandwidth bounds before taking the coordinator lock
    let validated_rate = match rate_mib_s {
        Some(r) => Some(
            crate::easytier::validate_rate_mib_s(r)
                .map_err(|e| (400u16, "invalid_rate", e.to_string()))?,
        ),
        None => None,
    };

    if allow.is_none() && validated_rate.is_none() {
        return Err((400, "missing_params", "缺少需要更新的中继参数".to_string()));
    }

    // Outside a room, update only the global bandwidth preference and never enable relay auth
    let (Some(coord), Some(room_auth_lock)) = (coord, room_auth_lock) else {
        if allow.is_some() {
            return Err((
                400,
                "no_active_room",
                "请先创建或加入房间后再设置房间联机互助".to_string(),
            ));
        }
        let rate = validated_rate.expect("validated above");
        let next_prefs = persist_rate(rate).map_err(|e| {
            (
                500,
                "persist_failed",
                format!("限速偏好持久化失败（{e}）"),
            )
        })?;
        return Ok(RoomRelayTxOutcome {
            preferences: next_prefs,
            room_relay_auth: None,
            applied_live: false,
            reconciled_after_timeout: false,
            relay_runtime: Value::Null,
        });
    };

    // Serialize policy changes under this session's coordinator lock
    let _coord_guard = coord.lock();

    if !is_still_active() {
        return Err((
            409,
            "room_session_changed",
            "当前房间会话已退出或已切换，本次中继策略请求已取消".to_string(),
        ));
    }

    // Snapshot room state briefly, never hold `room_auth_lock` across RPC or disk I/O
    let existing_auth = room_auth_lock.lock().clone();
    if allow.is_none() && existing_auth.sync_state == RelaySyncState::Uncertain {
        return Err((
            409,
            "relay_state_uncertain",
            "请先刷新核对或关闭联机互助，再调整限速".into(),
        ));
    }
    let prev_allow = existing_auth.consented && existing_auth.allow_relay;
    let prev_rate = existing_auth.rate_limit_mib_s;
    let revision = existing_auth.policy_revision.saturating_add(1);

    // Check `room_id` and user confirmation on a candidate copy before touching the core or disk
    let mut candidate = existing_auth.clone();
    if let Some(allow_val) = allow {
        let Some(target_room_id) = room_id.filter(|s| !s.is_empty()) else {
            return Err((400, "missing_room_id", "缺少当前房间标识".to_string()));
        };
        candidate = candidate
            .apply_room_decision(target_room_id, Some(allow_val), validated_rate, confirm)
            .map_err(|e| {
                let status = if target_room_id != existing_auth.room_id {
                    "room_id_mismatch"
                } else {
                    "missing_consent"
                };
                (400u16, status, e.to_string())
            })?;
    } else if let Some(rate) = validated_rate {
        if let Some(rid) = room_id.filter(|s| !s.is_empty()) {
            if rid != existing_auth.room_id {
                return Err((
                    400,
                    "room_id_mismatch",
                    "请求中的房间标识与当前活跃房间不匹配".to_string(),
                ));
            }
        }
        candidate.rate_limit_mib_s = rate;
    }

    let target_allow = candidate.consented && candidate.allow_relay;
    let target_rate = candidate.rate_limit_mib_s;
    room_auth_lock.lock().policy_revision = revision;

    let update_telemetry_runtime = |rt: &Value| {
        if let Some(tel) = telemetry_lock {
            if !rt.is_null() {
                tel.lock().cache_relay_status(rt, revision);
            }
        }
    };

    let commit_room_auth = |next: crate::easytier::RoomRelayAuth| {
        let mut guard = room_auth_lock.lock();
        *guard = next;
    };

    // Persist the global bandwidth preference after core RPC succeeds, roll back or reconcile on failure
    let finalize_after_core_applied = |runtime_val: Value,
                                       reconciled_after_timeout: bool,
                                       is_still_active: &mut FActive,
                                       get_prefs: &mut FGetPrefs,
                                       apply_rpc: &mut FRpc,
                                       query_status: &mut FQuery,
                                       persist_rate: &mut FPersist|
     -> Result<RoomRelayTxOutcome, (u16, &'static str, String)> {
        if !is_still_active() {
            return Err((
                409,
                "room_session_changed",
                "房间在策略更新期间已退出或已切换，本次请求已终止".to_string(),
            ));
        }

        let next_prefs = if let Some(rate) = validated_rate {
            match persist_rate(rate) {
                Ok(p) => p,
                Err(persist_err) => {
                    if !target_allow && prev_allow {
                        let mut stopped = candidate.clone();
                        stopped.policy_revision = revision;
                        stopped.sync_state = RelaySyncState::SafeStopped;
                        stopped.sync_warning = Some("中继已停用，限速偏好未保存".into());
                        commit_room_auth(stopped);
                        update_telemetry_runtime(&runtime_val);
                        return Err((500, "persist_failed_relay_off",
                            format!("联机互助已停用，限速偏好未保存（{persist_err}）")));
                    }
                    // Roll back the core policy, query authoritative core state if rollback fails or times out
                    let rb_outcome = apply_rpc(prev_allow, prev_rate);
                    if let RelayRpcOutcome::Applied(rb_rt) = rb_outcome {
                        if let Some((rb_allow, rb_rate)) =
                            parse_core_relay_state(&rb_rt, expected_room_network)
                        {
                            if rb_allow == prev_allow && rate_matches(rb_rate, prev_rate) {
                                update_telemetry_runtime(&rb_rt);
                                let mut rolled = existing_auth.clone();
                                rolled.policy_revision = revision;
                                rolled.sync_state = RelaySyncState::Synced;
                                rolled.sync_warning = None;
                                commit_room_auth(rolled);
                                return Err((
                                    500,
                                    "persist_failed_rolled_back",
                                    format!("限速偏好持久化失败（{persist_err}），已回滚本次中继策略变更"),
                                ));
                            }
                        }
                    }

                    // Rollback failed or indeterminate, reconcile against authoritative core state
                    match query_status() {
                        Ok(live_rt) => {
                            if let Some((live_allow, live_rate)) =
                                parse_core_relay_state(&live_rt, expected_room_network)
                            {
                                update_telemetry_runtime(&live_rt);
                                if live_allow == prev_allow && rate_matches(live_rate, prev_rate) {
                                    let mut synced = existing_auth.clone();
                                    synced.policy_revision = revision;
                                    synced.sync_state = RelaySyncState::Synced;
                                    synced.sync_warning = None;
                                    commit_room_auth(synced);
                                    return Err((
                                        500,
                                        "persist_failed_rolled_back",
                                        format!("限速偏好持久化失败（{persist_err}），经核对内核已回滚原策略"),
                                    ));
                                }
                                // Rollback did not revert the core, record its actual state
                                let mut actual = candidate.clone();
                                actual.allow_relay = live_allow;
                                actual.rate_limit_mib_s = live_rate;
                                actual.policy_revision = revision;
                                actual.sync_state = RelaySyncState::Uncertain;
                                actual.sync_warning = Some(
                                    "限速偏好未落盘且内核回滚失败，当前显示内核实际状态".into(),
                                );
                                commit_room_auth(actual);
                                return Err((
                                    500,
                                    "persist_and_rollback_failed",
                                    format!(
                                        "限速偏好持久化失败（{persist_err}），且内核回滚失败；已同步内核实际状态（当前中继{}）",
                                        if live_allow { "开启" } else { "关闭" }
                                    ),
                                ));
                            }
                        }
                        Err(_) => {}
                    }

                    // Both rollback and status query failed, attempt a bounded safe stop
                    if let RelayRpcOutcome::Applied(stop_rt) = apply_rpc(false, prev_rate) {
                        if parse_core_relay_state(&stop_rt, expected_room_network)
                            .is_some_and(|(allow, rate)| !allow && rate_matches(rate, prev_rate))
                        {
                            update_telemetry_runtime(&stop_rt);
                            let mut stopped = existing_auth.clone();
                            stopped.allow_relay = false;
                            stopped.policy_revision = revision;
                            stopped.sync_state = RelaySyncState::SafeStopped;
                            stopped.sync_warning = Some(
                                "限速落盘与回滚均失败，已安全停用联机互助，不影响本机游戏".into(),
                            );
                            commit_room_auth(stopped);
                            return Err((
                                500,
                                "persist_and_rollback_failed",
                                format!(
                                    "限速偏好持久化失败（{persist_err}）且回滚状态不可确认，已安全停用联机互助"
                                ),
                            ));
                        }
                    }

                    let mut uncertain = existing_auth.clone();
                    uncertain.policy_revision = revision;
                    uncertain.sync_state = RelaySyncState::Uncertain;
                    uncertain.sync_warning = Some(
                        "限速偏好落盘与内核回滚均失败，当前中继状态未知，请刷新核对".into(),
                    );
                    commit_room_auth(uncertain);
                    return Err((
                        500,
                        "persist_and_rollback_failed",
                        format!("限速偏好持久化失败（{persist_err}），且内核回滚与状态核对均未响应，当前中继状态未知"),
                    ));
                }
            }
        } else {
            get_prefs()
        };

        let mut committed = candidate.clone();
        committed.policy_revision = revision;
        committed.sync_state = RelaySyncState::Synced;
        committed.sync_warning = None;
        commit_room_auth(committed.clone());
        update_telemetry_runtime(&runtime_val);

        Ok(RoomRelayTxOutcome {
            preferences: next_prefs,
            room_relay_auth: Some(committed),
            applied_live: true,
            reconciled_after_timeout,
            relay_runtime: runtime_val,
        })
    };

    // Apply live EasyTier core policy without holding state locks
    let rpc_outcome = apply_rpc(target_allow, target_rate);

    if !is_still_active() {
        return Err((
            409,
            "room_session_changed",
            "房间在策略更新期间已退出或已切换，本次请求已终止".to_string(),
        ));
    }

    let rpc_outcome = match rpc_outcome {
        RelayRpcOutcome::Applied(resp)
            if !parse_core_relay_state(&resp, expected_room_network)
                .is_some_and(|(allow, rate)| allow == target_allow && rate_matches(rate, target_rate)) =>
        {
            RelayRpcOutcome::Uncertain("内核响应不完整或与请求策略不一致".into())
        }
        outcome => outcome,
    };

    match rpc_outcome {
        RelayRpcOutcome::Applied(resp) => finalize_after_core_applied(
            resp,
            false,
            &mut is_still_active,
            &mut get_prefs,
            &mut apply_rpc,
            &mut query_status,
            &mut persist_rate,
        ),
        RelayRpcOutcome::DefiniteError(err_msg) => {
            // Query authoritative core state even on error to keep local state aligned
            match query_status() {
                Ok(live_rt) => {
                    if let Some((live_allow, live_rate)) =
                        parse_core_relay_state(&live_rt, expected_room_network)
                    {
                        update_telemetry_runtime(&live_rt);
                        let mut synced = existing_auth.clone();
                        synced.policy_revision = revision;
                        reconcile_observed_policy(&mut synced, live_allow, live_rate);
                        commit_room_auth(synced);
                        if allow == Some(false) && live_allow {
                            return Err((
                                502,
                                "revoke_unconfirmed",
                                format!("撤权失败（{err_msg}），内核当前仍处于中继开启状态"),
                            ));
                        }
                        return Err((
                            502,
                            "rpc_definite_error",
                            format!("{err_msg}，已核对内核实际状态且未修改本地偏好"),
                        ));
                    }
                }
                Err(_) => {}
            }
            let mut uncertain = existing_auth.clone();
            uncertain.policy_revision = revision;
            uncertain.sync_state = RelaySyncState::Uncertain;
            uncertain.sync_warning = Some("内核策略更新失败且无法查询实时状态，请刷新核对".into());
            commit_room_auth(uncertain);
            Err((
                503,
                if allow == Some(false) {
                    "revoke_unconfirmed"
                } else {
                    "relay_state_uncertain"
                },
                format!("{err_msg}，且无法确认内核当前中继状态"),
            ))
        }
        RelayRpcOutcome::Uncertain(reason) => {
            // Never guess on timeout, dropped reply, or disconnect, query authoritative core state
            if let Ok(live_rt) = query_status() {
                if !is_still_active() {
                    return Err((
                        409,
                        "room_session_changed",
                        "房间在状态核对期间已退出或已切换，本次请求已终止".to_string(),
                    ));
                }
                if let Some((live_allow, live_rate)) =
                    parse_core_relay_state(&live_rt, expected_room_network)
                {
                    // Case 3a: RPC reply was lost, but the core applied the target state
                    if live_allow == target_allow && rate_matches(live_rate, target_rate) {
                        logging!(
                            "Relay",
                            "Relay RPC response unavailable; the core reports the requested policy"
                        );
                        return finalize_after_core_applied(
                            live_rt,
                            true,
                            &mut is_still_active,
                            &mut get_prefs,
                            &mut apply_rpc,
                            &mut query_status,
                            &mut persist_rate,
                        );
                    }

                    // Case 3b: core stayed in the previous state
                    if live_allow == prev_allow && rate_matches(live_rate, prev_rate) {
                        update_telemetry_runtime(&live_rt);
                        // Retry revocation once with a bound if the core is still relaying after a transient timeout
                        if allow == Some(false) && live_allow {
                            if let RelayRpcOutcome::Applied(r2) = apply_rpc(false, target_rate) {
                                if parse_core_relay_state(&r2, expected_room_network)
                                    .is_some_and(|(allow, rate)| !allow && rate_matches(rate, target_rate))
                                {
                                    return finalize_after_core_applied(
                                        r2,
                                        true,
                                        &mut is_still_active,
                                        &mut get_prefs,
                                        &mut apply_rpc,
                                        &mut query_status,
                                        &mut persist_rate,
                                    );
                                }
                            }
                            let mut still_on = existing_auth.clone();
                            still_on.allow_relay = true;
                            still_on.policy_revision = revision;
                            still_on.sync_state = RelaySyncState::Uncertain;
                            still_on.sync_warning = Some(
                                "撤权请求超时且内核仍处于中继开启状态，请重试关闭或退出房间"
                                    .into(),
                            );
                            commit_room_auth(still_on);
                            return Err((
                                503,
                                "revoke_unconfirmed",
                                format!(
                                    "{reason}，经核对内核仍处于中继开启状态，未完成撤权"
                                ),
                            ));
                        }
                        let mut unchanged = existing_auth.clone();
                        unchanged.policy_revision = revision;
                        unchanged.sync_state = RelaySyncState::Synced;
                        unchanged.sync_warning = None;
                        commit_room_auth(unchanged);
                        return Err((
                            502,
                            "rpc_timeout_unchanged",
                            format!("{reason}，已向内核核对策略未变化，本地配置未修改"),
                        ));
                    }

                    // Case 3c: core diverged (for example, restarted as unauthorized)
                    update_telemetry_runtime(&live_rt);
                    let mut diverged = existing_auth.clone();
                    diverged.policy_revision = revision;
                    reconcile_observed_policy(&mut diverged, live_allow, live_rate);
                    if diverged.sync_state == RelaySyncState::Synced {
                        diverged.sync_warning = Some("内核实际状态与请求不一致".into());
                    }
                    commit_room_auth(diverged);
                    return Err((
                        502,
                        "core_state_diverged",
                        format!(
                            "{reason}，内核实际状态为中继{}，已同步真实状态且未修改本地偏好",
                            if live_allow { "开启" } else { "关闭" }
                        ),
                    ));
                }
            }

            // Case 3d: status query also failed, attempt bounded safe-stop revocation so relay does not stay on silently (game traffic unaffected)
            if let RelayRpcOutcome::Applied(stop_rt) = apply_rpc(false, prev_rate) {
                if parse_core_relay_state(&stop_rt, expected_room_network)
                    .is_some_and(|(allow, rate)| !allow && rate_matches(rate, prev_rate)) {
                    update_telemetry_runtime(&stop_rt);
                    let mut stopped = existing_auth.clone();
                    stopped.allow_relay = false;
                    stopped.policy_revision = revision;
                    stopped.sync_state = RelaySyncState::SafeStopped;
                    stopped.sync_warning = Some(
                        "内核策略同步超时且状态无法核对，已安全停用联机互助，不影响本机游戏".into(),
                    );
                    commit_room_auth(stopped);
                    return Err((
                        503,
                        "relay_safe_stopped",
                        format!("{reason} 且状态核对失败，已安全停用本机联机互助（不影响本机游戏）"),
                    ));
                }
            }

            // Could neither confirm state nor stop relay, mark as `Uncertain` instead of assuming off
            let mut uncertain = existing_auth.clone();
            uncertain.policy_revision = revision;
            uncertain.sync_state = RelaySyncState::Uncertain;
            uncertain.sync_warning = Some(
                "内核未响应，当前联机互助状态未知，请刷新状态核对或退出房间后重试".into(),
            );
            commit_room_auth(uncertain);
            Err((
                503,
                if allow == Some(false) {
                    "revoke_unconfirmed"
                } else {
                    "relay_state_uncertain"
                },
                format!("{reason}，且无法确认内核当前中继状态，请刷新核对"),
            ))
        }
    }
}

#[cfg(not(target_os = "android"))]
pub(crate) fn relay_session_current(session: u64) -> bool {
    let (state, _, active) = snapshot_active_network();
    matches!(state, "host-ok" | "guest-ok")
        && active.is_some_and(|net| net.session_seq == session && net.session_alive.load(std::sync::atomic::Ordering::Acquire))
}

#[cfg(not(target_os = "android"))]
pub fn set_relay_policy(
    room_id: &str,
    session: u64,
    allow: Option<bool>,
    rate_mib_s: Option<f64>,
    confirm: bool,
) -> Result<Value, (u16, &'static str, String)> {
    let (state_name, _, active) = snapshot_active_network();
    if !matches!(state_name, "host-ok" | "guest-ok")
        || !active.as_ref().is_some_and(|net| net.session_seq == session)
    {
        return Err((409, "room_session_changed", "房间状态已变化".into()));
    }
    let outcome = execute_room_relay_transaction(
        active.as_ref().map(|n| n.relay_policy_coord.as_ref()),
        active.as_ref().map(|n| n.relay_auth.as_ref()),
        active.as_ref().map(|n| n.telemetry.as_ref()),
        active.as_ref().map_or("", |n| n.room_network.as_str()),
        || match active.as_ref() {
            Some(net) => is_session_still_current(net.session_seq, &net.session_alive),
            None => true,
        },
        Some(room_id),
        allow,
        rate_mib_s,
        confirm,
        crate::easytier::get_relay_preferences,
        |eff_allow, eff_rate| match active.as_ref() {
            Some(net) => crate::easytier::apply_relay_policy_rpc_detailed(
                &net.cli,
                net.rpc,
                &net.room_network,
                eff_allow,
                eff_rate,
            ),
            None => crate::easytier::RelayRpcOutcome::DefiniteError("无活跃房间".into()),
        },
        || match active.as_ref() {
            Some(net) => crate::easytier::query_relay_status_live_strict(&net.cli, net.rpc, &net.room_network),
            None => Err(crate::easytier::LiveQueryError::CliFailed("无活跃房间".into())),
        },
        crate::easytier::update_relay_rate_preference_checked,
    )?;

    Ok(json!({
        "ok": true,
        "preferences": outcome.preferences,
        "room_relay_auth": outcome.room_relay_auth,
        "applied_live": outcome.applied_live,
        "reconciled_after_timeout": outcome.reconciled_after_timeout,
        "relay_runtime": outcome.relay_runtime,
    }))
}

#[cfg(not(target_os = "android"))]
fn verify_live_alert_matches(
    live_e2e_status: Result<Value, crate::easytier::LiveQueryError>,
    expected_room_network: &str,
    peer_id: Option<u32>,
    endpoint_clean: Option<&str>,
    expected_fingerprint: Option<&str>,
    observed_fingerprint: Option<&str>,
) -> Result<(), (u16, &'static str, String)> {
    let status_val = match live_e2e_status {
        Ok(v) => v,
        Err(crate::easytier::LiveQueryError::Timeout) => {
            return Err((504, "live_query_timeout", "实时查询 E2E 告警超时，已拒绝重置".into()));
        }
        Err(crate::easytier::LiveQueryError::InvalidJson) => {
            return Err((502, "live_query_invalid_json", "实时 E2E 状态格式无效，已拒绝重置".into()));
        }
        Err(crate::easytier::LiveQueryError::StartFailed(e) | crate::easytier::LiveQueryError::CliFailed(e)) => {
            return Err((502, "live_query_failed", format!("实时查询 E2E 状态失败（{e}），已拒绝重置")));
        }
    };

    let Some(obj) = status_val.as_object() else {
        return Err((502, "e2e_status_malformed", "实时 E2E 状态对象缺失，已拒绝重置".into()));
    };

    let live_room = obj.get("room_name").and_then(|v| v.as_str()).unwrap_or("");
    if live_room.is_empty() || live_room != expected_room_network {
        return Err((409, "room_mismatch", "实时 E2E 状态所属房间与当前活跃房间不一致，已拒绝重置".into()));
    }

    let Some(alerts) = obj.get("alerts").and_then(|v| v.as_array()) else {
        return Err((502, "alerts_missing_or_invalid", "实时 E2E 告警字段缺失或类型错误，已拒绝重置".into()));
    };
    if alerts.is_empty() {
        return Err((409, "no_active_alert", "当前不存在匹配的活跃密钥变更告警，已拒绝重置".into()));
    }

    let exp_req = expected_fingerprint.map(|s| s.trim()).filter(|s| !s.is_empty());
    let obs_req = observed_fingerprint.map(|s| s.trim()).filter(|s| !s.is_empty());
    if exp_req.is_none() && obs_req.is_none() {
        return Err((400, "missing_fingerprint", "告警重置必须提供有效的期望或观测密钥指纹".into()));
    }

    let matched = alerts.iter().any(|alert| {
        let Some(aobj) = alert.as_object() else {
            return false;
        };
        let alert_reason = aobj.get("reason").and_then(|v| v.as_str()).unwrap_or("");
        if alert_reason.is_empty() || alert_reason.starts_with("trust_store_") || alert_reason == "local_identity_key_error" {
            return false;
        }
        let alert_exp = aobj.get("expected_fingerprint").and_then(|v| v.as_str()).unwrap_or("");
        let alert_obs = aobj.get("observed_fingerprint").and_then(|v| v.as_str()).unwrap_or("");
        if alert_exp.is_empty() || alert_obs.is_empty() {
            return false;
        }
        let peer_ok = peer_id.map_or(true, |pid| {
            aobj.get("peer_id").and_then(|v| v.as_u64()) == Some(pid as u64)
        });
        let ep_ok = endpoint_clean.map_or(true, |ep| {
            aobj.get("endpoint_hint").and_then(|v| v.as_str()) == Some(ep)
        });
        let exp_ok = exp_req.map_or(true, |fp| alert_exp == fp);
        let obs_ok = obs_req.map_or(true, |fp| alert_obs == fp);
        peer_ok && ep_ok && exp_ok && obs_ok
    });

    if !matched {
        return Err((409, "fingerprint_mismatch", "目标节点密钥指纹与实时告警不一致或告警已变化，已拒绝重置".into()));
    }
    Ok(())
}

#[cfg(not(target_os = "android"))]
fn reset_e2e_trust_with_ops<FQuery, FReset>(
    active_room_id: Option<&str>,
    active_room_network: Option<&str>,
    action: &str,
    room_id: &str,
    peer_id: Option<u32>,
    endpoint: Option<String>,
    expected_fingerprint: Option<&str>,
    observed_fingerprint: Option<&str>,
    clear_room: bool,
    confirm_scope: Option<&str>,
    manual_confirm: bool,
    query_live_e2e: FQuery,
    exec_reset_rpc: FReset,
) -> Result<Value, (u16, String, String)>
where
    FQuery: FnOnce() -> Result<Value, crate::easytier::LiveQueryError>,
    FReset: FnOnce(Option<u32>, Option<&str>, bool) -> Result<Value, (u16, String, String)>,
{
    let is_alert_reset = action == "reset_e2e_trust";
    let is_manual_reset = action == "manual_reset_e2e_trust";
    if !is_alert_reset && !is_manual_reset {
        return Err((400, "invalid_action".into(), "无效的信任重置操作意图".into()));
    }

    let (Some(cur_room_id), Some(cur_room_network)) = (active_room_id, active_room_network) else {
        return Err((400, "no_active_room".into(), "当前未处于房间联机状态".into()));
    };
    if room_id.is_empty() || room_id != cur_room_id {
        return Err((400, "room_id_mismatch".into(), "请求中的房间标识与当前活跃房间不匹配".into()));
    }

    let endpoint_clean = endpoint.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if clear_room {
        if confirm_scope != Some("current_room") || peer_id.is_some() || endpoint_clean.is_some() {
            return Err((
                400,
                "invalid_scope".into(),
                "重置整房间信任需显式指定 current_room 范围且不能混用单节点目标".into(),
            ));
        }
    } else if peer_id.is_none() && endpoint_clean.is_none() {
        return Err((
            400,
            "missing_target".into(),
            "请明确指定需要重新信任的节点标识或端点地址".into(),
        ));
    }

    if is_alert_reset {
        if clear_room {
            return Err((
                400,
                "invalid_scope".into(),
                "告警确认重置仅允许针对单个异常节点，全房重置请使用显式手动重置操作".into(),
            ));
        }
        // Alert-driven trust reset requires a live E2E alert fingerprint match (fail closed), never fall back to manual reset or stale telemetry
        verify_live_alert_matches(
            query_live_e2e(),
            cur_room_network,
            peer_id,
            endpoint_clean.as_deref(),
            expected_fingerprint,
            observed_fingerprint,
        )
        .map_err(|(code, st, msg)| (code, st.to_string(), msg))?;
    } else {
        // Explicit manual trust reset path (independent of alerts)
        if !manual_confirm {
            return Err((
                400,
                "missing_manual_confirm".into(),
                "主动手动重置信任必须提供显式用户确认（manual_confirm=true）".into(),
            ));
        }
        if expected_fingerprint.is_some() || observed_fingerprint.is_some() {
            return Err((
                400,
                "unexpected_fingerprint_for_manual_reset".into(),
                "带有告警指纹的重置请使用告警确认流程，不得降级为手动重置".into(),
            ));
        }
    }

    let resp = exec_reset_rpc(peer_id, endpoint_clean.as_deref(), clear_room)?;
    Ok(resp)
}

#[cfg(not(target_os = "android"))]
pub fn reset_e2e_trust(
    action: &str,
    room_id: &str,
    peer_id: Option<u32>,
    endpoint: Option<String>,
    expected_fingerprint: Option<&str>,
    observed_fingerprint: Option<&str>,
    clear_room: bool,
    confirm_scope: Option<&str>,
    manual_confirm: bool,
) -> Result<Value, (u16, String, String)> {
    let (_state_name, _room_code, active) = snapshot_active_network();
    let resp = reset_e2e_trust_with_ops(
        active.as_ref().map(|n| n.room_id.as_str()),
        active.as_ref().map(|n| n.room_network.as_str()),
        action,
        room_id,
        peer_id,
        endpoint,
        expected_fingerprint,
        observed_fingerprint,
        clear_room,
        confirm_scope,
        manual_confirm,
        || {
            let net = active.as_ref().ok_or_else(|| {
                crate::easytier::LiveQueryError::CliFailed("无活跃房间".into())
            })?;
            crate::easytier::query_e2e_status_live_strict(&net.cli, net.rpc)
        },
        |pid, ep, clear| {
            let net = active.as_ref().ok_or_else(|| {
                (400u16, "no_active_room".to_string(), "当前未处于房间联机状态".to_string())
            })?;
            crate::easytier::reset_e2e_trust_rpc(&net.cli, net.rpc, pid, ep, clear)
        },
    )?;

    let telemetry_val = if let Some(net) = active.as_ref() {
        refresh_e2e_telemetry(net);
        json!(net.telemetry.lock().clone())
    } else {
        Value::Null
    };
    Ok(json!({
        "ok": true,
        "result": resp,
        "telemetry": telemetry_val,
    }))
}

#[cfg(all(test, not(target_os = "android")))]
mod security_tests {
    use super::*;
    use crate::easytier::{LiveQueryError, RelayPreferences, RoomRelayAuth};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn live_alert_payload(room: &str, peer_id: u32, ep: &str, exp: &str, obs: &str) -> Value {
        json!({
            "room_name": room,
            "local_identity_fingerprint": "local-fp",
            "alerts": [{
                "peer_id": peer_id,
                "endpoint_hint": ep,
                "expected_fingerprint": exp,
                "observed_fingerprint": obs,
                "reason": "endpoint_identity_changed"
            }]
        })
    }

    #[test]
    fn shutdown_waits_for_host_closing_and_rejects_a_stale_generation() {
        let initial = AppState::acquire();
        let (previous, sharing) = initial.index();
        let capture = initial.set(AppState::HostClosing { notifying: false, releasing: false });
        assert!(!shutdown_desktop_room_at(Some(previous - sharing)));

        let task = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            capture.try_capture().unwrap().set(AppState::Waiting);
        });
        assert!(shutdown_desktop_room_at(None));
        task.join().unwrap();

        let (before, _) = AppState::acquire().index();
        assert!(shutdown_desktop_room_at(None));
        assert_eq!(AppState::acquire().index().0, before);
    }

    #[test]
    fn e2e_fingerprint_reset_strictly_fails_closed_without_invoking_rpc() {
        let cases: Vec<(&str, Result<Value, LiveQueryError>, Option<&str>, Option<&str>, u16)> = vec![
            ("wrong_expected_fp", Ok(live_alert_payload("room-net", 10, "10.144.144.1", "exp-1", "obs-1")), Some("wrong-exp"), Some("obs-1"), 409),
            ("wrong_observed_fp", Ok(live_alert_payload("room-net", 10, "10.144.144.1", "exp-1", "obs-1")), Some("exp-1"), Some("wrong-obs"), 409),
            ("alert_changed_after_confirm", Ok(live_alert_payload("room-net", 10, "10.144.144.1", "exp-1", "obs-2")), Some("exp-1"), Some("obs-1"), 409),
            ("empty_alerts", Ok(json!({ "room_name": "room-net", "alerts": [] })), Some("exp-1"), Some("obs-1"), 409),
            ("missing_alerts_field", Ok(json!({ "room_name": "room-net" })), Some("exp-1"), Some("obs-1"), 502),
            ("wrong_alerts_type", Ok(json!({ "room_name": "room-net", "alerts": "not-an-array" })), Some("exp-1"), Some("obs-1"), 502),
            ("non_object_status", Ok(json!("corrupt")), Some("exp-1"), Some("obs-1"), 502),
            ("room_mismatch_in_live_status", Ok(live_alert_payload("other-room", 10, "10.144.144.1", "exp-1", "obs-1")), Some("exp-1"), Some("obs-1"), 409),
            ("cli_failed", Err(LiveQueryError::CliFailed("exit 1".into())), Some("exp-1"), Some("obs-1"), 502),
            ("cli_timeout", Err(LiveQueryError::Timeout), Some("exp-1"), Some("obs-1"), 504),
            ("invalid_json", Err(LiveQueryError::InvalidJson), Some("exp-1"), Some("obs-1"), 502),
            ("missing_fingerprints_on_alert_reset", Ok(live_alert_payload("room-net", 10, "10.144.144.1", "exp-1", "obs-1")), None, None, 400),
            ("incomplete_alert_empty_fp", Ok(live_alert_payload("room-net", 10, "10.144.144.1", "", "obs-1")), Some("exp-1"), Some("obs-1"), 409),
        ];

        for (name, live_res, exp, obs, expected_code) in cases {
            let rpc_calls = AtomicUsize::new(0);
            let res = reset_e2e_trust_with_ops(
                Some("rid-1"),
                Some("room-net"),
                "reset_e2e_trust",
                "rid-1",
                Some(10),
                Some("10.144.144.1".into()),
                exp,
                obs,
                false,
                None,
                false,
                || live_res,
                |_, _, _| {
                    rpc_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({ "ok": true, "persisted": true, "cleared": true, "cleared_count": 1 }))
                },
            );
            let err = res.expect_err(&format!("case {name} must fail closed"));
            assert_eq!(err.0, expected_code, "case {name}: {err:?}");
            assert_eq!(rpc_calls.load(Ordering::SeqCst), 0, "case {name} must NOT invoke underlying reset RPC");
        }

        // Exact live-alert match succeeds with a single RPC call
        let rpc_calls = AtomicUsize::new(0);
        let ok = reset_e2e_trust_with_ops(
            Some("rid-1"),
            Some("room-net"),
            "reset_e2e_trust",
            "rid-1",
            Some(10),
            Some("10.144.144.1".into()),
            Some("exp-1"),
            Some("obs-1"),
            false,
            None,
            false,
            || Ok(live_alert_payload("room-net", 10, "10.144.144.1", "exp-1", "obs-1")),
            |_, _, _| {
                rpc_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ok": true, "persisted": true, "cleared": true, "cleared_count": 1 }))
            },
        );
        assert!(ok.is_ok());
        assert_eq!(rpc_calls.load(Ordering::SeqCst), 1);

        // Explicit manual reset requires `manual_confirm=true` and rejects mixed fingerprints
        let rpc_calls = AtomicUsize::new(0);
        assert!(reset_e2e_trust_with_ops(
            Some("rid-1"), Some("room-net"), "manual_reset_e2e_trust", "rid-1",
            None, None, None, None, true, Some("current_room"), false,
            || Err(LiveQueryError::Timeout),
            |_, _, _| { rpc_calls.fetch_add(1, Ordering::SeqCst); Ok(json!({ "ok": true })) },
        ).is_err());
        assert_eq!(rpc_calls.load(Ordering::SeqCst), 0);

        let manual_ok = reset_e2e_trust_with_ops(
            Some("rid-1"), Some("room-net"), "manual_reset_e2e_trust", "rid-1",
            None, None, None, None, true, Some("current_room"), true,
            || Err(LiveQueryError::Timeout),
            |_, _, _| { rpc_calls.fetch_add(1, Ordering::SeqCst); Ok(json!({ "ok": true, "persisted": true, "cleared": true, "cleared_count": 2 })) },
        );
        assert!(manual_ok.is_ok());
        assert_eq!(rpc_calls.load(Ordering::SeqCst), 1);

        // Propagate underlying RPC persistence failures, never return ok
        let persist_fail = reset_e2e_trust_with_ops(
            Some("rid-1"), Some("room-net"), "reset_e2e_trust", "rid-1",
            Some(10), Some("10.144.144.1".into()), Some("exp-1"), Some("obs-1"), false, None, false,
            || Ok(live_alert_payload("room-net", 10, "10.144.144.1", "exp-1", "obs-1")),
            |_, _, _| Err((500, "trust_store_replace_failed".into(), "disk locked".into())),
        );
        let err = persist_fail.unwrap_err();
        assert_eq!(err.0, 500);
        assert_eq!(err.1, "trust_store_replace_failed");
    }

    fn fake_core_status(room: &str, authorized: bool, rate_mib_s: f64) -> Value {
        json!({
            "room_name": room,
            "authorized": authorized,
            "rate_limit_bps": (rate_mib_s * 1024.0 * 1024.0).round() as u64,
        })
    }

    #[test]
    fn relay_refresh_failure_preserves_warning_with_cached_status() {
        use crate::easytier::{NetworkTelemetry, RelaySyncState};
        for cached in [Some(false), Some(true), None] {
            let mut auth = RoomRelayAuth::new_default_denied("room".into(), 4.0);
            auth.consented = true;
            auth.allow_relay = true;
            auth.sync_state = RelaySyncState::Uncertain;
            auth.sync_warning = Some("revoke unconfirmed".into());
            let auth = parking_lot::Mutex::new(auth);
            let telemetry = parking_lot::Mutex::new(NetworkTelemetry {
                relay_runtime: cached.map(|enabled| fake_core_status("net", enabled, 4.0)),
                ..NetworkTelemetry::default()
            });
            let coord = parking_lot::Mutex::new(());
            let observation = RelayObservation::begin(&coord, &auth, &telemetry).unwrap();
            let _coord = coord.lock();
            let mut auth = auth.lock();
            let mut telemetry = telemetry.lock();
            assert_eq!(reconcile_relay_refresh(observation, &mut auth, &mut telemetry, None, "net"), "failed");
            assert_eq!(auth.sync_state, RelaySyncState::Uncertain, "cached={cached:?}");
            assert_eq!(auth.sync_warning.as_deref(), Some("revoke unconfirmed"));
            assert!(auth.allow_relay);
        }
    }

    #[test]
    fn incomplete_relay_ack_requires_authoritative_read_and_never_persists_by_itself() {
        use crate::easytier::{RelayRpcOutcome, RelaySyncState};
        let prefs = RelayPreferences { version: 2, rate_limit_mib_s: 4.0 };
        for ack in [
            json!({}),
            json!({"authorized": false}),
            json!({"room_name": "", "authorized": false, "rate_limit_bps": 8388608}),
            json!({"room_name": "net", "rate_limit_bps": 8388608}),
            json!({"room_name": "net", "authorized": false}),
            json!({"room_name": "other", "authorized": false, "rate_limit_bps": 8388608}),
            json!({"room_name": "net", "authorized": "false", "rate_limit_bps": 8388608}),
            json!({"room_name": "net", "authorized": false, "rate_limit_bps": "8388608"}),
            json!({"room_name": "net", "authorized": false, "rate_limit_bps": -1}),
            json!({"room_name": "net", "authorized": false, "rate_limit_bps": 33_554_433}),
            json!({"room_name": "net", "authorized": false, "rate_limit_bps": 8_388_609}),
            json!({"room_name": "net", "authorized": false, "rate_limit_bps": 0}),
            fake_core_status("net", true, 8.0),
            json!("old status"),
        ] {
            let coord = parking_lot::Mutex::new(());
            let mut auth = RoomRelayAuth::new_default_denied("room".into(), 4.0);
            auth.consented = true;
            auth.allow_relay = true;
            let auth = parking_lot::Mutex::new(auth);
            let read = AtomicUsize::new(0);
            let persist = AtomicUsize::new(0);
            let result = execute_room_relay_transaction(
                Some(&coord), Some(&auth), None, "net", || true,
                Some("room"), Some(false), Some(8.0), false, || prefs.clone(),
                |_, _| RelayRpcOutcome::Applied(ack.clone()),
                || { read.fetch_add(1, Ordering::SeqCst); Err(LiveQueryError::Timeout) },
                |_| { persist.fetch_add(1, Ordering::SeqCst); Ok(prefs.clone()) },
            );
            assert_eq!(result.err().map(|error| (error.0, error.1)), Some((503, "revoke_unconfirmed")), "accepted {ack}");
            assert_eq!(read.load(Ordering::SeqCst), 1);
            assert_eq!(persist.load(Ordering::SeqCst), 0);
            let auth = auth.lock();
            assert_eq!(auth.sync_state, RelaySyncState::Uncertain);
            assert!(auth.allow_relay);
            assert!(auth.sync_warning.is_some());
        }
    }

    #[test]
    fn relay_refresh_older_results_cannot_clear_newer_failure_or_safe_stop() {
        use crate::easytier::{NetworkTelemetry, RelaySyncState};
        let coord = parking_lot::Mutex::new(());
        let auth = parking_lot::Mutex::new(RoomRelayAuth::new_default_denied("room".into(), 4.0));
        let telemetry = parking_lot::Mutex::new(NetworkTelemetry::default());
        let old = RelayObservation::begin(&coord, &auth, &telemetry).unwrap();
        let latest = RelayObservation::begin(&coord, &auth, &telemetry).unwrap();
        {
            let _guard = coord.lock();
            let mut auth = auth.lock();
            let mut telemetry = telemetry.lock();
            auth.sync_state = RelaySyncState::SafeStopped;
            auth.sync_warning = Some("stop acknowledged".into());
            assert_eq!(reconcile_relay_refresh(latest, &mut auth, &mut telemetry, None, "net"), "failed");
            let stale = fake_core_status("net", true, 8.0);
            assert_eq!(reconcile_relay_refresh(old, &mut auth, &mut telemetry, Some(&stale), "net"), "superseded");
            assert!(telemetry.relay_runtime.is_none());
            assert_eq!(auth.sync_state, RelaySyncState::SafeStopped);
            assert_eq!(auth.sync_warning.as_deref(), Some("stop acknowledged"));
        }
        let fresh = RelayObservation::begin(&coord, &auth, &telemetry).unwrap();
        let _guard = coord.lock();
        let mut auth = auth.lock();
        let mut telemetry = telemetry.lock();
        let closed = fake_core_status("net", false, 0.0);
        assert_eq!(reconcile_relay_refresh(fresh, &mut auth, &mut telemetry, Some(&closed), "net"), "confirmed");
        assert_eq!(auth.sync_state, RelaySyncState::SafeStopped);
        assert_eq!(telemetry.relay_sample_revision, Some(0));
    }

    #[test]
    fn relay_refresh_discards_result_after_policy_commit() {
        use crate::easytier::{NetworkTelemetry, RelayRpcOutcome, RelaySyncState};
        use std::sync::Barrier;
        for enable in [true, false] {
            let coord = parking_lot::Mutex::new(());
            let prefs = RelayPreferences { version: 2, rate_limit_mib_s: 4.0 };
            let mut initial = RoomRelayAuth::new_default_denied("room".into(), 4.0);
            initial.consented = true;
            initial.allow_relay = !enable;
            let auth = parking_lot::Mutex::new(initial);
            let telemetry = parking_lot::Mutex::new(NetworkTelemetry::default());
            let started = Barrier::new(2);
            let committed = Barrier::new(2);
            thread::scope(|scope| {
                let query = scope.spawn(|| {
                    let observation = RelayObservation::begin(&coord, &auth, &telemetry).unwrap();
                    let stale = fake_core_status("net", !enable, 4.0);
                    started.wait();
                    committed.wait();
                    let _guard = coord.lock();
                    reconcile_relay_refresh(observation, &mut auth.lock(), &mut telemetry.lock(), Some(&stale), "net")
                });
                started.wait();
                let result = execute_room_relay_transaction(
                    Some(&coord), Some(&auth), Some(&telemetry), "net", || true,
                    Some("room"), Some(enable), None, true, || prefs.clone(),
                    |allow, rate| RelayRpcOutcome::Applied(fake_core_status("net", allow, rate)),
                    || panic!("matching acknowledgement requires no follow-up query"),
                    |_| panic!("no preference change requested"),
                );
                committed.wait();
                assert!(result.is_ok());
                assert_eq!(query.join().unwrap(), "superseded");
            });
            let auth = auth.lock();
            let telemetry = telemetry.lock();
            assert_eq!(auth.allow_relay, enable);
            assert_eq!(auth.sync_state, RelaySyncState::Synced);
            assert_eq!(auth.policy_revision, 1);
            assert_eq!(telemetry.relay_sample_revision, Some(1));
            assert_eq!(telemetry.relay_runtime.as_ref().unwrap()["authorized"], enable);
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn relay_refresh_discards_results_after_core_exit_and_same_room_rejoin() {
        use crate::easytier::test_relay_session;
        use std::sync::Barrier;
        let room = Room::create();
        let host_state = |easytier| AppState::HostOk {
            secure: None,
            room: room.clone(),
            port: 0,
            easytier,
            profiles: vec![],
        };
        let (old, child) = test_relay_session("same-network");
        let state = parking_lot::Mutex::new(host_state(old));
        let old = active_network(&state.lock()).2.unwrap();
        let response = fake_core_status("same-network", false, 4.0);
        {
            let sampled = Barrier::new(2);
            let exited = Barrier::new(2);
            thread::scope(|scope| {
                let query = scope.spawn(|| {
                    let attempt = RelayObservation::begin(&old.relay_policy_coord, &old.relay_auth, &old.telemetry).unwrap();
                    sampled.wait();
                    exited.wait();
                    let _coord = old.relay_policy_coord.lock();
                    complete_relay_refresh(&state.lock(), &old, attempt, None)
                });
                sampled.wait();
                {
                    let mut child = child.lock();
                    child.kill().unwrap();
                    child.wait().unwrap();
                }
                exited.wait();
                assert_eq!(query.join().unwrap(), "superseded");
            });
            assert_eq!(old.telemetry.lock().relay_observation_committed, 0);
        }

        let (outgoing, _) = test_relay_session("same-network");
        *state.lock() = host_state(outgoing);
        let old = active_network(&state.lock()).2.unwrap();
        let sampled = Barrier::new(2);
        let rejoined = Barrier::new(2);
        thread::scope(|scope| {
            let query = scope.spawn(|| {
                let attempt = RelayObservation::begin(&old.relay_policy_coord, &old.relay_auth, &old.telemetry).unwrap();
                sampled.wait();
                rejoined.wait();
                let _coord = old.relay_policy_coord.lock();
                complete_relay_refresh(&state.lock(), &old, attempt, Some(&response))
            });
            sampled.wait();
            let (replacement, _) = test_relay_session("same-network");
            *state.lock() = host_state(replacement);
            let new = active_network(&state.lock()).2.unwrap();
            rejoined.wait();
            assert_eq!(query.join().unwrap(), "superseded");
            assert_eq!(new.room_id, old.room_id);
            assert_ne!(new.session_seq, old.session_seq);
            assert!(new.telemetry.lock().relay_runtime.is_none());
            assert_eq!(new.relay_auth.lock().policy_revision, 0);
        });
        assert!(old.telemetry.lock().relay_runtime.is_none());
    }

    #[test]
    fn confirmed_revoke_survives_preference_write_failure() {
        use crate::easytier::{RelayRpcOutcome, RelaySyncState};
        let coord = parking_lot::Mutex::new(());
        let mut initial = RoomRelayAuth::new_default_denied("room".into(), 4.0);
        initial.consented = true;
        initial.allow_relay = true;
        let auth = parking_lot::Mutex::new(initial);
        let result = execute_room_relay_transaction(
            Some(&coord), Some(&auth), None, "net", || true,
            Some("room"), Some(false), Some(8.0), false,
            || RelayPreferences { version: 2, rate_limit_mib_s: 4.0 },
            |allow, rate| {
                assert!(!allow, "disk failure must not re-enable relay");
                RelayRpcOutcome::Applied(fake_core_status("net", allow, rate))
            },
            || panic!("matching acknowledgement requires no follow-up query"),
            |_| Err("disk full".into()),
        );
        assert_eq!(result.err().map(|e| (e.0, e.1)), Some((500, "persist_failed_relay_off")));
        let auth = auth.lock();
        assert!(!auth.allow_relay);
        assert_eq!(auth.sync_state, RelaySyncState::SafeStopped);
    }

    #[test]
    fn relay_policy_failures_cause_zero_preference_side_effects() {
        use crate::easytier::{RelayRpcOutcome, RelaySyncState};
        let base_prefs = RelayPreferences { version: 2, rate_limit_mib_s: 4.0 };
        let coord = parking_lot::Mutex::new(());
        let room_a = parking_lot::Mutex::new(RoomRelayAuth::new_default_denied("room-a".into(), 4.0));

        // Mismatched `room_id` must not touch disk or RPC
        let persist_calls = AtomicUsize::new(0);
        let rpc_calls = AtomicUsize::new(0);
        let r = execute_room_relay_transaction(
            Some(&coord), Some(&room_a), None, "net-a", || true,
            Some("room-wrong"), Some(true), Some(8.0), true,
            || base_prefs.clone(),
            |allow, rate| { rpc_calls.fetch_add(1, Ordering::SeqCst); RelayRpcOutcome::Applied(fake_core_status("net-a", allow, rate)) },
            || Ok(fake_core_status("net-a", false, 4.0)),
            |rate| { persist_calls.fetch_add(1, Ordering::SeqCst); Ok(RelayPreferences { version: 2, rate_limit_mib_s: rate }) },
        );
        assert_eq!(r.err().unwrap().1, "room_id_mismatch");
        assert_eq!(persist_calls.load(Ordering::SeqCst), 0);
        assert_eq!(rpc_calls.load(Ordering::SeqCst), 0);

        // Missing user confirmation must not touch disk or RPC
        let r = execute_room_relay_transaction(
            Some(&coord), Some(&room_a), None, "net-a", || true,
            Some("room-a"), Some(true), Some(8.0), false,
            || base_prefs.clone(),
            |allow, rate| { rpc_calls.fetch_add(1, Ordering::SeqCst); RelayRpcOutcome::Applied(fake_core_status("net-a", allow, rate)) },
            || Ok(fake_core_status("net-a", false, 4.0)),
            |rate| { persist_calls.fetch_add(1, Ordering::SeqCst); Ok(RelayPreferences { version: 2, rate_limit_mib_s: rate }) },
        );
        assert_eq!(r.err().unwrap().1, "missing_consent");
        assert_eq!(persist_calls.load(Ordering::SeqCst), 0);
        assert_eq!(rpc_calls.load(Ordering::SeqCst), 0);

        // Invalid bandwidth values must not touch disk or RPC
        let r = execute_room_relay_transaction(
            Some(&coord), Some(&room_a), None, "net-a", || true,
            Some("room-a"), Some(true), Some(999.0), true,
            || base_prefs.clone(),
            |allow, rate| { rpc_calls.fetch_add(1, Ordering::SeqCst); RelayRpcOutcome::Applied(fake_core_status("net-a", allow, rate)) },
            || Ok(fake_core_status("net-a", false, 4.0)),
            |rate| { persist_calls.fetch_add(1, Ordering::SeqCst); Ok(RelayPreferences { version: 2, rate_limit_mib_s: rate }) },
        );
        assert_eq!(r.err().unwrap().1, "invalid_rate");
        assert_eq!(persist_calls.load(Ordering::SeqCst), 0);
        assert_eq!(rpc_calls.load(Ordering::SeqCst), 0);

        // Enabling auth without an active room must not write to disk
        let r = execute_room_relay_transaction(
            None, None, None, "", || true,
            Some("room-a"), Some(true), Some(8.0), true,
            || base_prefs.clone(),
            |_, _| panic!("no RPC without room"),
            || Err(LiveQueryError::Timeout),
            |rate| { persist_calls.fetch_add(1, Ordering::SeqCst); Ok(RelayPreferences { version: 2, rate_limit_mib_s: rate }) },
        );
        assert_eq!(r.err().unwrap().1, "no_active_room");
        assert_eq!(persist_calls.load(Ordering::SeqCst), 0);

        // Explicit RPC failure must not write to disk and must keep synced state
        let r = execute_room_relay_transaction(
            Some(&coord), Some(&room_a), None, "net-a", || true,
            Some("room-a"), Some(true), Some(8.0), true,
            || base_prefs.clone(),
            |_, _| RelayRpcOutcome::DefiniteError("core rejected".into()),
            || Ok(fake_core_status("net-a", false, 4.0)),
            |rate| { persist_calls.fetch_add(1, Ordering::SeqCst); Ok(RelayPreferences { version: 2, rate_limit_mib_s: rate }) },
        );
        assert_eq!(r.err().unwrap().1, "rpc_definite_error");
        assert_eq!(persist_calls.load(Ordering::SeqCst), 0);
        assert!(!room_a.lock().allow_relay);
        assert_eq!(room_a.lock().sync_state, RelaySyncState::Synced);

        // Roll back via RPC and return 500 if persistence fails after RPC succeeds
        let rpc_log = parking_lot::Mutex::new(Vec::<(bool, f64)>::new());
        let r = execute_room_relay_transaction(
            Some(&coord), Some(&room_a), None, "net-a", || true,
            Some("room-a"), Some(true), Some(8.0), true,
            || base_prefs.clone(),
            |allow, rate| { rpc_log.lock().push((allow, rate)); RelayRpcOutcome::Applied(fake_core_status("net-a", allow, rate)) },
            || Ok(fake_core_status("net-a", false, 4.0)),
            |_| Err("disk full".into()),
        );
        let err = r.err().unwrap();
        assert_eq!(err.0, 500);
        assert_eq!(err.1, "persist_failed_rolled_back");
        assert_eq!(*rpc_log.lock(), vec![(true, 8.0), (false, 4.0)]);
        assert!(!room_a.lock().allow_relay);
        assert_eq!(room_a.lock().sync_state, RelaySyncState::Synced);

        // Updating bandwidth outside a room succeeds while keeping relay unauthorized
        let out = execute_room_relay_transaction(
            None, None, None, "", || true,
            None, None, Some(2.0), false,
            || base_prefs.clone(),
            |_, _| panic!("no RPC when inactive"),
            || Err(LiveQueryError::Timeout),
            |rate| Ok(RelayPreferences { version: 2, rate_limit_mib_s: rate }),
        ).unwrap();
        assert_eq!(out.preferences.rate_limit_mib_s, 2.0);
        assert!(out.room_relay_auth.is_none());
        assert!(!out.applied_live);

        // Authorize `room-a` normally
        let out2 = execute_room_relay_transaction(
            Some(&coord), Some(&room_a), None, "net-a", || true,
            Some("room-a"), Some(true), Some(6.0), true,
            || base_prefs.clone(),
            |allow, rate| RelayRpcOutcome::Applied(fake_core_status("net-a", allow, rate)),
            || Ok(fake_core_status("net-a", true, 6.0)),
            |rate| Ok(RelayPreferences { version: 2, rate_limit_mib_s: rate }),
        ).unwrap();
        assert_eq!(out2.preferences.rate_limit_mib_s, 6.0);
        assert!(out2.applied_live);
        assert!(out2.room_relay_auth.as_ref().unwrap().allow_relay);
    }

    #[test]
    fn relay_rpc_uncertainty_reconciliation_rollback_and_restart_scenarios() {
        use crate::easytier::{RelayRpcOutcome, RelaySyncState};
        let base_prefs = RelayPreferences { version: 2, rate_limit_mib_s: 4.0 };
        let coord = parking_lot::Mutex::new(());

        // Case A: core applied change but reply was lost (`Uncertain`), reconcile via live query and persist
        let room = parking_lot::Mutex::new(RoomRelayAuth::new_default_denied("room-a".into(), 4.0));
        let core_state = parking_lot::Mutex::new((false, 4.0f64));
        let persisted_rate = parking_lot::Mutex::new(4.0f64);
        let res = execute_room_relay_transaction(
            Some(&coord), Some(&room), None, "net-a", || true,
            Some("room-a"), Some(true), Some(8.0), true,
            || base_prefs.clone(),
            |allow, rate| {
                *core_state.lock() = (allow, rate);
                RelayRpcOutcome::Uncertain("reply dropped".into())
            },
            || {
                let (a, r) = *core_state.lock();
                Ok(fake_core_status("net-a", a, r))
            },
            |rate| {
                *persisted_rate.lock() = rate;
                Ok(RelayPreferences { version: 2, rate_limit_mib_s: rate })
            },
        ).unwrap();
        assert!(res.reconciled_after_timeout);
        assert!(room.lock().allow_relay);
        assert_eq!(room.lock().rate_limit_mib_s, 8.0);
        assert_eq!(*persisted_rate.lock(), 8.0);
        assert_eq!(room.lock().sync_state, RelaySyncState::Synced);

        // Case B: RPC timed out with no core change, return 502 `rpc_timeout_unchanged` without persisting
        let pref_writes = AtomicUsize::new(0);
        let err = execute_room_relay_transaction(
            Some(&coord), Some(&room), None, "net-a", || true,
            Some("room-a"), None, Some(2.0), false,
            || RelayPreferences { version: 2, rate_limit_mib_s: 8.0 },
            |_, _| RelayRpcOutcome::Uncertain("timeout".into()),
            || Ok(fake_core_status("net-a", true, 8.0)),
            |rate| { pref_writes.fetch_add(1, Ordering::SeqCst); Ok(RelayPreferences { version: 2, rate_limit_mib_s: rate }) },
        ).err().unwrap();
        assert_eq!(err.0, 502);
        assert_eq!(err.1, "rpc_timeout_unchanged");
        assert_eq!(pref_writes.load(Ordering::SeqCst), 0);
        assert_eq!(room.lock().rate_limit_mib_s, 8.0);

        // Case C: core restarted unauthorized mid-update, sync local `room_auth` after detecting divergence
        let err = execute_room_relay_transaction(
            Some(&coord), Some(&room), None, "net-a", || true,
            Some("room-a"), None, Some(2.0), false,
            || RelayPreferences { version: 2, rate_limit_mib_s: 8.0 },
            |_, _| RelayRpcOutcome::Uncertain("connection reset".into()),
            || Ok(fake_core_status("net-a", false, 4.0)),
            |rate| { pref_writes.fetch_add(1, Ordering::SeqCst); Ok(RelayPreferences { version: 2, rate_limit_mib_s: rate }) },
        ).err().unwrap();
        assert_eq!(err.0, 502);
        assert_eq!(err.1, "core_state_diverged");
        assert_eq!(pref_writes.load(Ordering::SeqCst), 0);
        assert!(!room.lock().allow_relay);
        assert_eq!(room.lock().rate_limit_mib_s, 4.0);

        // Case D: revoke timeout plus query failure triggers safe stop, record `SafeStopped` on success or `Uncertain` on failure
        {
            let mut g = room.lock();
            g.consented = true;
            g.allow_relay = true;
            g.sync_state = RelaySyncState::Synced;
        }
        let call_n = AtomicUsize::new(0);
        let err_safe = execute_room_relay_transaction(
            Some(&coord), Some(&room), None, "net-a", || true,
            Some("room-a"), Some(false), None, false,
            || base_prefs.clone(),
            |allow, rate| {
                let n = call_n.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    RelayRpcOutcome::Uncertain("first timeout".into())
                } else {
                    assert!(!allow, "safe-stop must disable relay");
                    RelayRpcOutcome::Applied(fake_core_status("net-a", false, rate))
                }
            },
            || Err(LiveQueryError::Timeout),
            |rate| Ok(RelayPreferences { version: 2, rate_limit_mib_s: rate }),
        ).err().unwrap();
        assert_eq!(err_safe.0, 503);
        assert_eq!(err_safe.1, "relay_safe_stopped");
        assert!(!room.lock().allow_relay);
        assert_eq!(room.lock().sync_state, RelaySyncState::SafeStopped);

        // Keep `Uncertain` when revoke, query, and safe stop all fail, never pretend relay is off
        {
            let mut g = room.lock();
            g.allow_relay = true;
            g.sync_state = RelaySyncState::Synced;
        }
        let err_uncertain = execute_room_relay_transaction(
            Some(&coord), Some(&room), None, "net-a", || true,
            Some("room-a"), Some(false), None, false,
            || base_prefs.clone(),
            |_, _| RelayRpcOutcome::Uncertain("core hung".into()),
            || Err(LiveQueryError::Timeout),
            |rate| Ok(RelayPreferences { version: 2, rate_limit_mib_s: rate }),
        ).err().unwrap();
        assert_eq!(err_uncertain.0, 503);
        assert_eq!(err_uncertain.1, "revoke_unconfirmed");
        assert!(room.lock().allow_relay, "must NOT mark relay closed when unconfirmed");
        assert_eq!(room.lock().sync_state, RelaySyncState::Uncertain);

        // Case E: both persist and rollback failed while core stays on, sync actual state and return `persist_and_rollback_failed` (500)
        let room_rb = parking_lot::Mutex::new(RoomRelayAuth::new_default_denied("room-rb".into(), 4.0));
        let core_rb = parking_lot::Mutex::new((false, 4.0f64));
        let rb_calls = AtomicUsize::new(0);
        let err_rb = execute_room_relay_transaction(
            Some(&coord), Some(&room_rb), None, "net-rb", || true,
            Some("room-rb"), Some(true), Some(8.0), true,
            || base_prefs.clone(),
            |allow, rate| {
                let n = rb_calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    *core_rb.lock() = (allow, rate);
                    RelayRpcOutcome::Applied(fake_core_status("net-rb", allow, rate))
                } else {
                    RelayRpcOutcome::Uncertain("rollback timeout".into())
                }
            },
            || {
                let (a, r) = *core_rb.lock();
                Ok(fake_core_status("net-rb", a, r))
            },
            |_| Err("read-only disk".into()),
        ).err().unwrap();
        assert_eq!(err_rb.0, 500);
        assert_eq!(err_rb.1, "persist_and_rollback_failed");
        assert!(room_rb.lock().allow_relay, "must reflect actual live core state when rollback failed");
        assert_eq!(room_rb.lock().rate_limit_mib_s, 8.0);
        assert_eq!(room_rb.lock().sync_state, RelaySyncState::Uncertain);
    }

    #[test]
    fn relay_policy_concurrent_requests_and_room_lifecycle_aba_are_serialized() {
        use crate::easytier::RelayRpcOutcome;
        use std::sync::{Arc, Barrier};
        use std::sync::atomic::AtomicBool;

        // Deterministic barrier test: concurrent auth, revoke, and rate changes in one room must serialize and match the core
        let coord = Arc::new(parking_lot::Mutex::new(()));
        let room_auth = Arc::new(parking_lot::Mutex::new(RoomRelayAuth::new_default_denied("room-conc".into(), 4.0)));
        let core_state = Arc::new(parking_lot::Mutex::new((false, 4.0f64)));
        let prefs = Arc::new(parking_lot::Mutex::new(RelayPreferences { version: 2, rate_limit_mib_s: 4.0 }));
        let active_rpc_overlap = Arc::new(AtomicUsize::new(0));
        let max_rpc_overlap = Arc::new(AtomicUsize::new(0));

        // Pre-confirm once so auth, revoke, and rate changes race in arbitrary order
        execute_room_relay_transaction(
            Some(&coord), Some(&room_auth), None, "net-c", || true,
            Some("room-conc"), Some(true), Some(4.0), true,
            || prefs.lock().clone(),
            |allow, rate| { *core_state.lock() = (allow, rate); RelayRpcOutcome::Applied(fake_core_status("net-c", allow, rate)) },
            || { let (a, r) = *core_state.lock(); Ok(fake_core_status("net-c", a, r)) },
            |rate| { let p = RelayPreferences { version: 2, rate_limit_mib_s: rate }; *prefs.lock() = p.clone(); Ok(p) },
        ).unwrap();

        let barrier = Arc::new(Barrier::new(4));
        let ops: Vec<(Option<bool>, Option<f64>)> = vec![
            (Some(true), Some(8.0)),
            (Some(false), None),
            (None, Some(2.0)),
            (Some(false), Some(1.0)),
        ];
        let mut handles = Vec::new();
        for (allow_opt, rate_opt) in ops {
            let coord = coord.clone();
            let room_auth = room_auth.clone();
            let core_state = core_state.clone();
            let prefs = prefs.clone();
            let barrier = barrier.clone();
            let active_rpc_overlap = active_rpc_overlap.clone();
            let max_rpc_overlap = max_rpc_overlap.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                execute_room_relay_transaction(
                    Some(&coord), Some(&room_auth), None, "net-c", || true,
                    Some("room-conc"), allow_opt, rate_opt, true,
                    || prefs.lock().clone(),
                    |allow, rate| {
                        let cur = active_rpc_overlap.fetch_add(1, Ordering::SeqCst) + 1;
                        max_rpc_overlap.fetch_max(cur, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(12));
                        *core_state.lock() = (allow, rate);
                        active_rpc_overlap.fetch_sub(1, Ordering::SeqCst);
                        RelayRpcOutcome::Applied(fake_core_status("net-c", allow, rate))
                    },
                    || { let (a, r) = *core_state.lock(); Ok(fake_core_status("net-c", a, r)) },
                    |rate| {
                        let p = RelayPreferences { version: 2, rate_limit_mib_s: rate };
                        *prefs.lock() = p.clone();
                        Ok(p)
                    },
                )
            }));
        }
        for h in handles {
            h.join().unwrap().unwrap();
        }
        // Verify strict mutual exclusion in the RPC critical section
        assert_eq!(max_rpc_overlap.load(Ordering::SeqCst), 1, "concurrent RPCs must never overlap on same room");
        let final_local = room_auth.lock().clone();
        let final_core = *core_state.lock();
        assert_eq!(final_local.allow_relay, final_core.0, "local allow_relay diverged from core");
        assert!((final_local.rate_limit_mib_s - final_core.1).abs() < 1e-6, "local rate diverged from core");
        assert_eq!(final_local.policy_revision, 5);

        // 20 rapid toggle clicks: zero divergence and strictly monotonic revisions
        for i in 0..20u64 {
            let allow = i % 2 == 0;
            let rate = if i % 3 == 0 { Some(2.0) } else { Some(4.0) };
            execute_room_relay_transaction(
                Some(&coord), Some(&room_auth), None, "net-c", || true,
                Some("room-conc"), Some(allow), rate, true,
                || prefs.lock().clone(),
                |a, r| { *core_state.lock() = (a, r); RelayRpcOutcome::Applied(fake_core_status("net-c", a, r)) },
                || { let (a, r) = *core_state.lock(); Ok(fake_core_status("net-c", a, r)) },
                |r| { let p = RelayPreferences { version: 2, rate_limit_mib_s: r }; *prefs.lock() = p.clone(); Ok(p) },
            ).unwrap();
        }
        assert_eq!(room_auth.lock().allow_relay, core_state.lock().0);
        assert_eq!(room_auth.lock().policy_revision, 25);

        // Leave/switch/same-name ABA scenario: old request pauses in session 1 RPC while session 1 exits and session 2 starts
        let current_active_session = Arc::new(AtomicUsize::new(1));
        let session1_alive = Arc::new(AtomicBool::new(true));
        let session1_coord = Arc::new(parking_lot::Mutex::new(()));
        let session1_auth = Arc::new(parking_lot::Mutex::new(RoomRelayAuth::new_default_denied("same-room".into(), 4.0)));
        let session2_auth = Arc::new(parking_lot::Mutex::new(RoomRelayAuth::new_default_denied("same-room".into(), 4.0)));
        let s1_pref_writes = Arc::new(AtomicUsize::new(0));
        let rpc_entered = Arc::new(Barrier::new(2));
        let rpc_release = Arc::new(Barrier::new(2));

        let t_active = current_active_session.clone();
        let t_alive = session1_alive.clone();
        let t_coord = session1_coord.clone();
        let t_auth = session1_auth.clone();
        let t_writes = s1_pref_writes.clone();
        let t_entered = rpc_entered.clone();
        let t_release = rpc_release.clone();
        let stale_thread = std::thread::spawn(move || {
            execute_room_relay_transaction(
                Some(&t_coord), Some(&t_auth), None, "same-net",
                || t_alive.load(Ordering::SeqCst) && t_active.load(Ordering::SeqCst) == 1,
                Some("same-room"), Some(true), Some(8.0), true,
                || RelayPreferences { version: 2, rate_limit_mib_s: 4.0 },
                |allow, rate| {
                    t_entered.wait();
                    t_release.wait();
                    RelayRpcOutcome::Applied(fake_core_status("same-net", allow, rate))
                },
                || Ok(fake_core_status("same-net", true, 8.0)),
                |r| {
                    t_writes.fetch_add(1, Ordering::SeqCst);
                    Ok(RelayPreferences { version: 2, rate_limit_mib_s: r })
                },
            )
        });

        // Wait for the old request to enter RPC, then tear down session 1 and start session 2
        rpc_entered.wait();
        session1_alive.store(false, Ordering::SeqCst);
        current_active_session.store(2, Ordering::SeqCst);
        rpc_release.wait();

        let stale_err = stale_thread.join().unwrap().err().unwrap();
        assert_eq!(stale_err.0, 409);
        assert_eq!(stale_err.1, "room_session_changed");
        assert_eq!(s1_pref_writes.load(Ordering::SeqCst), 0, "stale session must never write global prefs");
        assert!(!session2_auth.lock().allow_relay, "recreated same-name room must remain default-deny");
        assert!(!session2_auth.lock().consented, "recreated same-name room must not inherit consent");
    }
}
