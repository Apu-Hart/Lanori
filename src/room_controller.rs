use crate::identity::{LocalIdentity, sanitize_nickname, valid_nickname};
use crate::session::{now_unix_secs, random_id_hex};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};

pub const MIN_ROOM_CAPACITY: usize = 2;
pub const MAX_ROOM_CAPACITY: usize = 20;
pub const DEFAULT_ROOM_CAPACITY: usize = 8;
const INVITE_SECONDS: u64 = 15 * 60;
const MEMBER_IDLE_SECONDS: u64 = 60;

#[derive(Clone, Debug)]
pub struct RoomConfig {
    pub name: String,
    pub max_players: usize,
}

pub const MIN_ROOM_NAME: usize = 4;
pub const MAX_ROOM_NAME: usize = 20;
const ROOM_NAME_WIRE_BYTES: usize = 1024;

pub fn edit_room_name(raw: &str) -> String {
    let filtered: String = raw.chars().filter(|ch| {
        !ch.is_control() && !matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}'
            | '\u{00ad}' | '\u{200b}' | '\u{feff}')
    }).collect();
    let mut name = String::new();
    for cluster in filtered.trim_start().graphemes(true).take(MAX_ROOM_NAME) {
        if name.len() + cluster.len() > ROOM_NAME_WIRE_BYTES {
            break;
        }
        name.push_str(cluster);
    }
    name
}

pub fn sanitize_room_name(raw: &str) -> String {
    edit_room_name(raw).trim_end().to_owned()
}

pub fn room_name_error(raw: &str) -> Option<&'static str> {
    let name = sanitize_room_name(raw);
    if name.is_empty() {
        Some("请输入房间名字")
    } else if name.graphemes(true).filter(|cluster| {
        cluster.chars().any(|ch| !ch.is_whitespace() && !matches!(ch,
            '\u{034f}' | '\u{115f}' | '\u{1160}' | '\u{180b}'..='\u{180f}'
            | '\u{200c}' | '\u{200d}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}'))
    }).count() < MIN_ROOM_NAME {
        Some("房间名字至少4个字")
    } else {
        None
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Invitation {
    pub network_code: String,
    pub room_id: String,
    pub host: String,
    pub tls_certificate: String,
    pub generation: u64,
    pub expiry: u64,
    signature: String,
}

impl Invitation {
    fn transcript(&self) -> Vec<u8> {
        serde_json::to_vec(&("terralink-invite-v1", &self.network_code, &self.room_id,
            &self.host, &self.tls_certificate, self.generation, self.expiry)).unwrap()
    }

    pub fn valid(&self, now: u64) -> bool {
        self.expiry > now && self.expiry <= now.saturating_add(INVITE_SECONDS + 60)
            && LocalIdentity::verify_hex(&self.host, &self.transcript(), &self.signature)
    }

    pub fn certificate(&self) -> Option<Vec<u8>> {
        URL_SAFE_NO_PAD.decode(&self.tls_certificate).ok()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Player {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GameLan {
    pub(crate) port: std::num::NonZeroU16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) payload: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Roster {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) game_ready: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) game_lan: Option<GameLan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) game_revision: Option<u64>,
    #[serde(default)]
    pub close_notice: bool,
    #[serde(default)]
    pub nickname_updates: bool,
    #[serde(default)]
    pub member_rtt: bool,
    pub room_name: String,
    pub capacity: usize,
    pub members: Vec<Player>,
    #[serde(default, skip_deserializing)]
    pub pending: Vec<Player>,
}

impl Roster {
    pub fn host_id(&self) -> Option<&str> {
        // Host is always placed first in the authoritative roster snapshot
        self.members.first().map(|player| player.id.as_str())
    }
}

#[derive(Serialize, Deserialize)]
pub enum Admission {
    Pending,
    Granted { token: String, roster: Roster },
    Denied,
    Full,
    Expired,
    Closed,
}

struct Member {
    player: Player,
    token: String,
    last_seen: u64,
    rtt: Option<(Instant, Duration)>,
    revoked: watch::Sender<bool>,
    flows: Arc<Semaphore>,
    close_slot: Arc<Semaphore>,
    rtt_slot: Arc<Semaphore>,
    rtt_responder: Option<mpsc::Sender<oneshot::Sender<()>>>,
    last_rtt_probe: Option<Instant>,
}

struct State {
    config: RoomConfig,
    host_name: String,
    generation: u64,
    members: BTreeMap<String, Member>,
    blocked: BTreeSet<String>,
    closed: bool,
    game_ended: bool,
    closed_members: Vec<String>,
    kicked_tokens: BTreeSet<String>,
}

pub enum CloseSubscription {
    Closed,
    Active {
        closed: watch::Receiver<bool>,
        revoked: watch::Receiver<bool>,
        nickname_changes: watch::Receiver<u64>,
        _slot: OwnedSemaphorePermit,
    },
}

fn token_matches(token: &str, known: &str) -> bool {
    token.len() == 64 && token.as_bytes().iter().zip(known.as_bytes())
        .fold(0, |difference, (a, b)| difference | (a ^ b)) == 0
}

pub(crate) static LOCAL_ROSTER_CHANGED: std::sync::LazyLock<watch::Sender<()>> =
    std::sync::LazyLock::new(|| watch::channel(()).0);

pub struct AuthoritativeRoomController {
    pub room_id: String,
    host: LocalIdentity,
    network_code: String,
    certificate: String,
    state: Mutex<State>,
    room_closed: watch::Sender<bool>,
    nickname_changes: watch::Sender<u64>,
}

impl AuthoritativeRoomController {
    pub fn create(config: RoomConfig, host: LocalIdentity, host_name: String,
                  network_code: String, certificate: &[u8]) -> Result<Arc<Self>, &'static str> {
        let name = sanitize_room_name(&config.name);
        if room_name_error(&name).is_some() || !(MIN_ROOM_CAPACITY..=MAX_ROOM_CAPACITY).contains(&config.max_players) {
            return Err("房间名字或人数无效");
        }
        Ok(Arc::new(Self {
            room_id: random_id_hex(16),
            host,
            network_code,
            certificate: URL_SAFE_NO_PAD.encode(certificate),
            state: Mutex::new(State {
                config: RoomConfig { name, ..config },
                host_name: sanitize_nickname(&host_name),
                generation: 1, members: BTreeMap::new(),
                blocked: BTreeSet::new(), closed: false, game_ended: false, closed_members: Vec::new(), kicked_tokens: BTreeSet::new(),
            }),
            room_closed: watch::channel(false).0,
            nickname_changes: watch::channel(0).0,
        }))
    }

    pub fn offer(&self) -> Invitation {
        let generation = self.state.lock().generation;
        let mut invite = Invitation {
            network_code: self.network_code.clone(), host: self.host.public_key_hex.clone(),
            room_id: self.room_id.clone(), tls_certificate: self.certificate.clone(),
            generation, expiry: now_unix_secs() + INVITE_SECONDS, signature: String::new(),
        };
        invite.signature = self.host.sign_hex(&invite.transcript());
        invite
    }

    pub fn admit(&self, continuation: &Invitation, id: &str, name: &str, now: u64) -> Admission {
        let mut state = self.state.lock();
        state.prune(now);
        if state.closed {
            if *self.room_closed.borrow() && continuation.room_id == self.room_id
                && continuation.host == self.host.public_key_hex && continuation.valid(now)
            {
                return Admission::Closed;
            }
            return Admission::Denied;
        }
        if state.blocked.contains(id) || id == self.host.public_key_hex { return Admission::Denied; }
        if continuation.room_id != self.room_id || continuation.host != self.host.public_key_hex
            || continuation.generation != state.generation || !continuation.valid(now)
        {
            return Admission::Expired;
        }
        if let Some(member) = state.members.get_mut(id) {
            member.last_seen = now;
            let token = member.token.clone();
            return Admission::Granted { token, roster: self.roster_locked(&state) };
        }

        let player = Player { id: id.into(), name: sanitize_nickname(name) };
        if state.members.len() + 1 >= state.config.max_players {
            logging!("room", @WARN "Admission refused: room full ({}/{})", state.members.len() + 1, state.config.max_players);
            return Admission::Full;
        }
        let token = random_id_hex(32);
        let (revoked, _) = watch::channel(false);
        state.members.insert(id.into(), Member {
            player, token: token.clone(), last_seen: now, rtt: None, revoked,
            flows: Arc::new(Semaphore::new(8)), close_slot: Arc::new(Semaphore::new(1)),
            rtt_slot: Arc::new(Semaphore::new(1)), rtt_responder: None, last_rtt_probe: None,
        });
        logging!("room", "Members: {}/{}", state.members.len() + 1, state.config.max_players);
        Admission::Granted { token, roster: self.roster_locked(&state) }
    }

    pub(crate) fn update_config(&self, config: RoomConfig) -> Result<Roster, &'static str> {
        if let Some(error) = room_name_error(&config.name) {
            return Err(error);
        }
        if !(MIN_ROOM_CAPACITY..=MAX_ROOM_CAPACITY).contains(&config.max_players) {
            return Err("人数上限须在 2–20 人之间");
        }
        let name = sanitize_room_name(&config.name);
        let mut state = self.state.lock();
        state.prune(now_unix_secs());
        if state.closed {
            return Err("房间已关闭");
        }
        if config.max_players <= state.members.len() {
            return Err("人数上限不能少于当前成员数");
        }
        let capacity = state.config.max_players;
        let renamed = name != state.config.name;
        state.config = RoomConfig { name, ..config };
        if capacity != state.config.max_players {
            logging!("room", "Capacity changed: {} -> {}", capacity, state.config.max_players);
        }
        if renamed {
            logging!("room", "Room name changed");
        }
        if renamed || capacity != state.config.max_players {
            self.roster_changed();
        }
        Ok(self.roster_locked(&state))
    }

    pub fn kick(&self, id: &str) -> bool {
        let mut state = self.state.lock();
        let Some(member) = state.members.remove(id) else { return false; };
        state.blocked.insert(id.into());
        state.generation += 1;
        state.kicked_tokens.insert(member.token);
        member.revoked.send_replace(true);
        logging!("room", "Member removed, members: {}/{}", state.members.len() + 1, state.config.max_players);
        true
    }

    pub fn leave(&self, token: &str) {
        let mut state = self.state.lock();
        if let Some(id) = state.member_id(token)
            && let Some(member) = state.members.remove(&id)
        {
            member.revoked.send_replace(true);
            logging!("room", "Member left, members: {}/{}", state.members.len() + 1, state.config.max_players);
        }
    }

    pub fn close(&self) {
        self.stop(false, false);
    }

    pub fn close_with_notice(&self) -> bool {
        self.stop(true, false)
    }

    pub(crate) fn close_after_game(&self) -> bool {
        self.stop(true, true)
    }

    pub(crate) fn game_ended(&self) -> bool {
        self.state.lock().game_ended
    }

    fn stop(&self, notify: bool, game_ended: bool) -> bool {
        let mut state = self.state.lock();
        if state.closed {
            return false;
        }
        state.prune(now_unix_secs());
        state.closed = true;
        state.game_ended = game_ended;
        let members = std::mem::take(&mut state.members);
        let notifying = notify && !members.is_empty();
        if notify {
            state.closed_members = members.values().map(|member| member.token.clone()).collect();
            self.room_closed.send_replace(true);
        }
        for (_, member) in members {
            member.revoked.send_replace(true);
        }
        notifying
    }

    pub(crate) fn kicked_for(&self, token: &str) -> bool {
        self.state.lock().kicked_tokens.iter().any(|known| token_matches(known, token))
    }

    pub fn closed_for(&self, token: &str) -> bool {
        self.state.lock().closed_members.iter().any(|known| token_matches(known, token))
    }

    pub fn subscribe_close(&self, token: &str) -> Option<CloseSubscription> {
        let mut state = self.state.lock();
        state.prune(now_unix_secs());
        if state.closed {
            return state.closed_members.iter().any(|known| token_matches(token, known))
                .then_some(CloseSubscription::Closed);
        }
        let member = state.members.get(&state.member_id(token)?)?;
        Some(CloseSubscription::Active {
            closed: self.room_closed.subscribe(),
            revoked: member.revoked.subscribe(),
            nickname_changes: self.nickname_changes.subscribe(),
            _slot: member.close_slot.clone().try_acquire_owned().ok()?,
        })
    }

    pub fn authorize_flow(&self, token: &str) -> Option<(String, watch::Receiver<bool>, OwnedSemaphorePermit)> {
        let mut state = self.state.lock();
        state.prune(now_unix_secs());
        let id = state.member_id(token)?;
        let member = state.members.get(&id)?;
        Some((id, member.revoked.subscribe(), member.flows.clone().try_acquire_owned().ok()?))
    }

    pub(crate) fn rename_host(&self, name: &str) {
        let mut state = self.state.lock();
        if !state.closed && valid_nickname(name) && state.host_name != name {
            state.host_name = name.into();
            self.roster_changed();
        }
    }

    fn roster_changed(&self) {
        self.nickname_changes.send_modify(|revision| *revision += 1);
        LOCAL_ROSTER_CHANGED.send_replace(());
    }

    pub fn roster(&self, token: Option<&str>, nickname: Option<&str>) -> Option<Roster> {
        let mut state = self.state.lock();
        let now = now_unix_secs();
        state.prune(now);
        if state.closed { return None; }
        if let Some(token) = token {
            let id = state.member_id(token)?;
            let member = state.members.get_mut(&id)?;
            member.last_seen = now;
            if let Some(name) = nickname.filter(|name| valid_nickname(name) && *name != member.player.name) {
                member.player.name = name.into();
                self.roster_changed();
            }
        }
        Some(self.roster_locked(&state))
    }

    pub(crate) fn open_rtt_responder(&self, token: &str)
        -> Option<(watch::Receiver<bool>, mpsc::Receiver<oneshot::Sender<()>>)>
    {
        let mut state = self.state.lock();
        state.prune(now_unix_secs());
        let id = state.member_id(token)?;
        let member = state.members.get_mut(&id)?;
        if member.rtt_responder.as_ref().is_some_and(|sender| !sender.is_closed()) {
            return None;
        }
        let (sender, receiver) = mpsc::channel(1);
        member.rtt_responder = Some(sender);
        Some((member.revoked.subscribe(), receiver))
    }

    pub(crate) fn open_rtt_source(&self, token: &str)
        -> Option<(String, watch::Receiver<bool>, OwnedSemaphorePermit)>
    {
        let mut state = self.state.lock();
        state.prune(now_unix_secs());
        let id = state.member_id(token)?;
        let member = state.members.get(&id)?;
        let slot = member.rtt_slot.clone().try_acquire_owned().ok()?;
        Some((id, member.revoked.subscribe(), slot))
    }

    pub(crate) fn route_rtt_probe(&self, source: &str, token: &str, target: &str)
        -> Option<oneshot::Receiver<()>>
    {
        let mut state = self.state.lock();
        state.prune(now_unix_secs());
        let member = state.members.get_mut(source)?;
        if !token_matches(token, &member.token)
            || member.last_rtt_probe.is_some_and(|last| last.elapsed() < Duration::from_millis(900))
        {
            return None;
        }
        member.last_rtt_probe = Some(Instant::now());
        if source == target {
            return None;
        }
        let responder = state.members.get(target)?.rtt_responder.as_ref()?;
        let (reply, result) = oneshot::channel();
        responder.try_send(reply).ok()?;
        Some(result)
    }

    pub(crate) fn record_member_rtt(&self, token: &str, elapsed: Duration) {
        let mut state = self.state.lock();
        if let Some(id) = state.member_id(token)
            && let Some(member) = state.members.get_mut(&id)
        {
            member.rtt = Some((Instant::now(), elapsed));
        }
    }

    pub(crate) fn member_rtt_ms(&self) -> BTreeMap<String, f64> {
        self.state.lock().members.iter().filter_map(|(id, member)| {
            let (sampled, elapsed) = member.rtt?;
            (sampled.elapsed() <= Duration::from_secs(8))
                .then(|| (id.clone(), elapsed.as_secs_f64() * 1000.0))
        }).collect()
    }

    fn roster_locked(&self, state: &State) -> Roster {
        let host = Player { id: self.host.public_key_hex.clone(), name: state.host_name.clone() };
        let members = std::iter::once(host).chain(state.members.values().map(|m| m.player.clone())).collect();
        Roster { game_ready: None, game_lan: None, game_revision: None, close_notice: true, nickname_updates: true, member_rtt: true, room_name: state.config.name.clone(), capacity: state.config.max_players, members, pending: Vec::new() }
    }
}

impl State {
    fn member_id(&self, token: &str) -> Option<String> {
        self.members.iter().find(|(_, member)| token_matches(&member.token, token))
            .map(|(id, _)| id.clone())
    }

    fn prune(&mut self, now: u64) {
        self.members.retain(|_, member| {
            if now.saturating_sub(member.last_seen) < MEMBER_IDLE_SECONDS { return true; }
            member.revoked.send_replace(true);
            false
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_names_do_not_share_membership_or_kick_state() {
        let host = LocalIdentity::test_identity(11);
        let host_id = host.public_key_hex.clone();
        let first = LocalIdentity::test_identity(12).public_key_hex;
        let second = LocalIdentity::test_identity(13).public_key_hex;
        let room = AuthoritativeRoomController::create(
            RoomConfig { name: "测试房间".into(), max_players: 3 },
            host, "白桦".into(), "K/7M2X9A4P".into(), b"cert",
        ).unwrap();
        let invite = room.offer();
        let Admission::Granted { token: first_token, .. } = room.admit(&invite, &first, "白桦", now_unix_secs()) else {
            panic!("first guest was rejected");
        };
        let Admission::Granted { token: second_token, roster } = room.admit(&invite, &second, "白桦", now_unix_secs()) else {
            panic!("second guest was rejected");
        };
        assert_eq!(roster.host_id(), Some(host_id.as_str()));
        assert_eq!(roster.members.len(), 3);
        assert!(roster.members.iter().all(|player| player.name == "白桦"));
        assert_ne!(first_token, second_token);

        let renamed = room.roster(Some(&second_token), Some("松影")).unwrap();
        assert!(renamed.members.iter().any(|p| p.id == second && p.name == "松影"));
        assert!(renamed.members.iter().any(|p| p.id == first && p.name == "白桦"));
        assert!(!room.kick(&host_id));
        assert!(room.kick(&first));
        assert!(room.roster(Some(&first_token), None).is_none());
        let left = room.roster(Some(&second_token), None).unwrap();
        assert_eq!(left.host_id(), Some(host_id.as_str()));
        assert_eq!(left.members.len(), 2);
    }
}
