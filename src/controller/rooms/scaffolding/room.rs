use crate::controller::scaffolding::{MACHINE_ID, VENDOR};
use crate::controller::states::{AppState, AppStateCapture};
use crate::controller::{ConnectionDifficulty, ExceptionType, Room, RoomKind, SCAFFOLDING_PORT};
use crate::easytier;
use crate::easytier::argument::{Argument, PortForward, Proto};
use crate::easytier::publics::PublicServers;
use crate::easytier::EasyTierMember;
use crate::mc::fakeserver::FakeServer;
use crate::mc::GameTarget;
use crate::mc::scanning::MinecraftScanner;
#[cfg(windows)]
use crate::mc::scanning::HostSearch;
use crate::mc::status;
use crate::ports::PortRequest;
use crate::scaffolding::client::ClientSession;
use crate::scaffolding::profile::{Profile, ProfileKind, ProfileSnapshot};
use crate::scaffolding::PacketResponse;
use rand_core::{OsRng, TryRngCore};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::mem::{transmute, MaybeUninit};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
use std::str::FromStr;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const CONTROL_INTERVAL: Duration = Duration::from_secs(5);
const CONTROL_RETRY_INTERVAL: Duration = Duration::from_secs(2);
const CONTROL_RETRY_LIMIT: u8 = 3;
const GUEST_PROFILE_TIMEOUT: Duration = Duration::from_secs(45);

const CODE_LETTER_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const CODE_BODY_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const CODE_BODY_LENGTH: usize = 8;
const CODE_NETWORK_NAME_PREFIX: &str = "terralink-sc-";
const CODE_DERIVATION_CONTEXT: &[u8] = b"terralink-short-code-v1";

/// Canonical 10-char invite code: 1 letter, `/`, and 8 alphanumerics
pub fn canonical_code(raw: &str) -> Option<String> {
    let bytes = raw.trim().to_ascii_uppercase().into_bytes();
    if bytes.len() != CODE_BODY_LENGTH + 2
        || !CODE_LETTER_ALPHABET.contains(&bytes[0])
        || bytes[1] != b'/'
        || !bytes[2..].iter().all(|byte| CODE_BODY_ALPHABET.contains(byte))
    {
        return None;
    }
    String::from_utf8(bytes).ok()
}

struct RandomBytes {
    buffer: [u8; 32],
    position: usize,
}

impl RandomBytes {
    fn new() -> Option<Self> {
        let mut source = Self { buffer: [0; 32], position: 32 };
        source.refill()?;
        Some(source)
    }

    fn refill(&mut self) -> Option<()> {
        OsRng.try_fill_bytes(&mut self.buffer).ok()?;
        self.position = 0;
        Some(())
    }

    fn next(&mut self) -> Option<u8> {
        if self.position == self.buffer.len() {
            self.refill()?;
        }
        let byte = self.buffer[self.position];
        self.position += 1;
        Some(byte)
    }
}

fn sample_from_alphabet(alphabet: &[u8], draw: &mut impl FnMut() -> Option<u8>) -> Option<u8> {
    // Reject bytes >= `256 - 256 % len` to avoid modulo bias across the alphabet
    let limit = 256 - 256 % alphabet.len();
    loop {
        let byte = draw()?;
        if usize::from(byte) < limit {
            return Some(alphabet[usize::from(byte) % alphabet.len()]);
        }
    }
}

fn generate_code() -> Option<String> {
    let mut bytes = RandomBytes::new()?;
    let mut code = String::with_capacity(CODE_BODY_LENGTH + 2);
    let mut draw = || bytes.next();
    code.push(sample_from_alphabet(CODE_LETTER_ALPHABET, &mut draw)? as char);
    code.push('/');
    for _ in 0..CODE_BODY_LENGTH {
        code.push(sample_from_alphabet(CODE_BODY_ALPHABET, &mut draw)? as char);
    }
    Some(code)
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    const BLOCK_SIZE: usize = 64;

    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        key_block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for (index, byte) in key_block.iter().enumerate() {
        ipad[index] ^= byte;
        opad[index] ^= byte;
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner.finalize());
    outer.finalize().into()
}

fn hkdf_extract(salt: &[u8], secret: &[u8]) -> [u8; 32] {
    hmac_sha256(salt, secret)
}

fn hkdf_expand(prk: &[u8; 32], info: &[u8], output: &mut [u8]) {
    let mut previous: Vec<u8> = Vec::new();
    for (counter, chunk) in output.chunks_mut(32).enumerate() {
        let mut message = previous;
        message.extend_from_slice(info);
        message.push(counter as u8 + 1);
        let block = hmac_sha256(prk, &message);
        chunk.copy_from_slice(&block[..chunk.len()]);
        previous = block.to_vec();
    }
}

fn derive_network(code: &str) -> (String, String) {
    // 10-char codes have ~46 bits of entropy, use HMAC domain separation so visible network names do not expose the secret
    let prk = hkdf_extract(CODE_DERIVATION_CONTEXT, code.as_bytes());
    let mut name_seed = [0u8; 16];
    hkdf_expand(&prk, b"network-name", &mut name_seed);
    let mut secret_seed = [0u8; 32];
    hkdf_expand(&prk, b"network-secret", &mut secret_seed);
    (format!("{CODE_NETWORK_NAME_PREFIX}{}", hex::encode(name_seed)), hex::encode(secret_seed))
}

fn build_room(canonical: &str) -> Room {
    let (network_name, network_secret) = derive_network(canonical);
    Room {
        code: canonical.to_string(),
        network_name,
        network_secret,
        kind: RoomKind::Scaffolding,
        #[cfg(not(target_os = "android"))]
        access: None,
    }
}

pub fn create_room() -> Room {
    let code = generate_code().expect("OS random source is unavailable");
    build_room(&code)
}

pub fn parse(code: &str) -> Option<Room> {
    let canonical = canonical_code(code)?;
    Some(build_room(&canonical))
}

#[cfg(not(target_os = "android"))]
#[derive(Default)]
struct ListenerWatch {
    owner: Option<u32>,
    misses: u8,
}

#[cfg(not(target_os = "android"))]
impl ListenerWatch {
    /// `observed`: table query failed (`None`), listener absent (`Some(None)`), or matched listener with host PID (`Some(Some(pid))`)
    fn observe(&mut self, observed: Option<Option<u32>>) -> bool {
        match observed {
            None => {}
            Some(None) => self.misses += 1,
            Some(Some(pid)) => match self.owner {
                None => { self.owner = Some(pid); self.misses = 0; }
                Some(expected) if expected == pid => self.misses = 0,
                Some(_) => self.misses += 1,
            },
        }
        self.misses >= 4
    }
}

#[cfg(all(not(target_os = "android"), not(windows)))]
fn listener_alive(game: GameTarget) -> Option<Option<u32>> {
    match std::net::TcpStream::connect_timeout(&game.address, Duration::from_millis(250)) {
        Ok(_) => Some(Some(0)),
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => Some(None),
        Err(_) => None,
    }
}

#[cfg(windows)]
fn listener_alive(game: GameTarget) -> Option<Option<u32>> {
    crate::mc::windows::listener_present(game).map(|present| {
        if present { game.owner } else { None }
    })
}

#[cfg(test)]
mod listener_tests {
    use super::ListenerWatch;

    #[test]
    fn a_lan_listener_must_be_absent_for_four_checks() {
        let mut watch = ListenerWatch::default();
        assert!(!watch.observe(Some(Some(4211))));
        for _ in 0..3 {
            assert!(!watch.observe(Some(None)));
        }
        assert!(watch.observe(Some(None)));
    }

    #[test]
    fn listener_table_failures_never_count_as_room_closed() {
        let mut watch = ListenerWatch::default();
        watch.observe(Some(Some(4211)));
        for _ in 0..8 {
            assert!(!watch.observe(None));
        }
        for _ in 0..3 {
            assert!(!watch.observe(Some(None)));
        }
        assert!(watch.observe(Some(None)));
    }

    #[test]
    fn a_foreign_process_reusing_the_port_counts_as_closed() {
        let mut watch = ListenerWatch::default();
        assert!(!watch.observe(Some(Some(4211))));
        assert!(!watch.observe(Some(Some(4211))));
        for _ in 0..3 {
            assert!(!watch.observe(Some(Some(99))));
        }
        assert!(watch.observe(Some(Some(99))));
    }

    #[cfg(windows)]
    #[test]
    fn windows_listener_table_reports_the_owning_process_id() {
        use super::{GameTarget, listener_alive};
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let target = GameTarget {
            address: listener.local_addr().unwrap(),
            owner: Some(std::process::id()),
        };
        assert_eq!(listener_alive(target), Some(Some(std::process::id())));
        let mut watch = ListenerWatch::default();
        assert!(!watch.observe(listener_alive(target)));
        assert!(!watch.observe(listener_alive(target)));
        drop(listener);
        // OS listener tables lag briefly after socket close, recheck before giving up
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match listener_alive(target) {
                Some(None) => break,
                None => break,
                Some(Some(_)) if std::time::Instant::now() >= deadline => {
                    panic!("listener entry lingered after close");
                }
                Some(Some(_)) => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
        }
        if matches!(listener_alive(target), Some(None)) {
            for _ in 0..3 {
                assert!(!watch.observe(listener_alive(target)));
            }
            assert!(watch.observe(listener_alive(target)));
        }
    }
}

pub(crate) fn start_host(
    room: Room, game: GameTarget, player: Option<String>, capture: AppStateCapture,
    public_servers: PublicServers, scanner: MinecraftScanner,
) {
    #[cfg(not(target_os = "android"))]
    let started = Instant::now();
    let port = game.port();
    #[cfg(target_os = "android")]
    drop(scanner);
    #[cfg(not(target_os = "android"))]
    let secure = match &room.access {
        Some(crate::controller::RoomAccess::Host { config, identity }) => {
            match crate::secure_room::HostRoom::start(config.clone(), identity.clone(),
                player.clone().unwrap_or_default(), room.code.clone(), game)
            {
                Ok(host) => Some(host),
                Err(err) => {
                    logging!("Room", "Cannot start secure room listener: {}", err);
                    if let Some(state) = capture.try_capture() {
                        state.set(AppState::Exception { kind: ExceptionType::HostEasytierCrash });
                    }
                    return;
                }
            }
        }
        _ => None,
    };

    let mut args = compute_arguments(&room, public_servers);
    args.push(Argument::IPv4(Ipv4Addr::new(10, 144, 144, 1)));
    #[cfg(not(target_os = "android"))]
    let secure_port = secure.as_ref().map(|host| {
        // EasyTier truncates route hostnames at 32 bytes, keep the broadcast name short as `terralink-room-{port}`
        // Full room identity rides in the signed offer, derived networks already isolate rooms
        args.push(Argument::HostName(Cow::Owned(format!("terralink-room-{}", host.port))));
        args.push(Argument::TcpWhitelist(host.port));
        args.push(Argument::UdpWhitelist(0));
        #[cfg(windows)]
        host.refresh_lan(game, &scanner);
        host.port
    });
    #[cfg(target_os = "android")]
    let secure_port: Option<u16> = None;
    if secure_port.is_none() {
        let scaffolding = *SCAFFOLDING_PORT;
        args.push(Argument::HostName(Cow::Owned(format!("scaffolding-mc-server-{scaffolding}"))));
        args.push(Argument::TcpWhitelist(scaffolding));
        args.push(Argument::TcpWhitelist(port));
        args.push(Argument::UdpWhitelist(port));
    }

    #[cfg(not(target_os = "android"))]
    let lifecycle_id = secure.as_ref().map(|host| host.authority.room_id.clone());
    #[cfg(not(target_os = "android"))]
    let capacity = secure.as_ref().and_then(|host| host.authority.roster(None, None)).map(|roster| roster.capacity);
    #[cfg(all(not(windows), not(target_os = "android")))]
    drop(scanner);
    let easytier = easytier::create(args);
    let capture = {
        let Some(state) = capture.try_capture() else {
            return;
        };
        state.set(AppState::HostOk {
            #[cfg(not(target_os = "android"))]
            secure,
            room,
            port,
            easytier,
            profiles: vec![(
                SystemTime::now(),
                ProfileSnapshot {
                    machine_id: MACHINE_ID.to_string(),
                    name: player.unwrap_or("Terracotta Anonymous Host".to_string()),
                    vendor: VENDOR.to_string(),
                    kind: ProfileKind::HOST
                }.into_profile()
            )],
        })
    };

    #[cfg(not(target_os = "android"))]
    if let Some(capacity) = capacity {
        logging!("room", "Room created, capacity={}, elapsed_ms={}", capacity, started.elapsed().as_millis());
    }
    thread::spawn(move || {
        let mut counter = 0;
        #[cfg(not(target_os = "android"))]
        let mut game = game;
        #[cfg(not(target_os = "android"))]
        let mut listener_watch = ListenerWatch::default();
        #[cfg(windows)]
        let mut search = HostSearch::default();
        #[cfg(not(target_os = "android"))]
        if lifecycle_id.is_some() {
            listener_watch.observe(listener_alive(game));
        }
        #[cfg(windows)]
        let mut announcement_revision = 0;
        #[cfg(windows)]
        let mut next_listener_check = Instant::now() + Duration::from_secs(2);
        loop {
            #[cfg(not(target_os = "android"))]
            let lifecycle = lifecycle_id.as_deref();
            #[cfg(target_os = "android")]
            let lifecycle: Option<&str> = None;
            #[cfg(windows)]
            if lifecycle.is_some() {
                let changed = scanner.wait_for_change(
                    &mut announcement_revision,
                    next_listener_check.saturating_duration_since(Instant::now()),
                );
                if changed && Instant::now() < next_listener_check {
                    let Some(state) = capture.try_capture() else { return };
                    if listener_watch.misses == 0
                        && let AppState::HostOk { secure: Some(host), .. } = state.as_ref()
                    {
                        host.refresh_lan(game, &scanner);
                    }
                    continue;
                }
                next_listener_check = Instant::now() + Duration::from_secs(2);
            } else {
                thread::sleep(Duration::from_secs(5));
            }
            #[cfg(not(windows))]
            thread::sleep(Duration::from_secs(if lifecycle.is_some() { 2 } else { 5 }));

            if !capture.can_capture() {
                return;
            }
            #[cfg(not(target_os = "android"))]
            if let Some(id) = lifecycle {
                let last_misses = listener_watch.misses;
                let expired = listener_watch.observe(listener_alive(game));
                if listener_watch.misses > 0 {
                    let Some(state) = capture.try_capture() else { return };
                    if let AppState::HostOk { secure: Some(host), .. } = state.as_ref() {
                        host.set_game(None);
                    }
                }
                #[cfg(windows)]
                let replacement = if listener_watch.misses > 0 && game.owner.is_some() {
                    search.find(&scanner.announcements(), Some(game))
                } else { None };
                #[cfg(not(windows))]
                let replacement = None;
                if let Some(next) = replacement {
                    let Some(mut state) = capture.try_capture() else { return };
                    if let AppState::HostOk { secure: Some(host), port: current, .. } = state.as_mut_ref() {
                        logging!("LAN", "Host game target changed from port {} to {}", game.port(), next.port());
                        host.set_game(Some(next));
                        game = next;
                        *current = game.port();
                        listener_watch.misses = 0;
                    }
                } else if expired {
                    crate::controller::close_room_after_game(id);
                    return;
                } else if listener_watch.misses == 0 && last_misses > 0 {
                    let Some(state) = capture.try_capture() else { return };
                    if let AppState::HostOk { secure: Some(host), .. } = state.as_ref() {
                        host.set_game(Some(game));
                    }
                }
            }
            #[cfg(windows)]
            if lifecycle.is_some() && listener_watch.misses == 0 {
                let Some(state) = capture.try_capture() else { return };
                if let AppState::HostOk { secure: Some(host), .. } = state.as_ref() {
                    host.refresh_lan(game, &scanner);
                }
            }
            if lifecycle.is_none() && check_mc_conn(port) {
                counter = 0;
            } else if lifecycle.is_none() {
                counter += 1;
                if counter >= 3 {
                    let Some(state) = capture.try_capture() else {
                        return;
                    };
                    state.set(AppState::Exception { kind: ExceptionType::PingServerRst });
                    return;
                }
            }

            let Some(mut state) = capture.try_capture() else {
                return;
            };
            let AppState::HostOk { easytier, profiles, .. } = state.as_mut_ref() else {
                unreachable!();
            };

            if !easytier.is_alive() {
                state.set(AppState::Exception { kind: ExceptionType::HostEasytierCrash });
                return;
            }

            let mut changed = false;
            let now = SystemTime::now();
            for i in (1..profiles.len()).rev() {
                let (time, profile) = &profiles[i];
                if now.duration_since(*time).is_ok_and(|d| d >= GUEST_PROFILE_TIMEOUT) {
                    logging!("RoomExperiment", "Removing guest {}: timeout.", profile.get_name());
                    profiles.remove(i);
                    changed = true;
                }
            }
            if changed {
                state.increase_shared();
            }
        }
    });
}

pub fn start_guest(room: Room, player: Option<String>, capture: AppStateCapture, public_servers: PublicServers) {
    #[cfg(not(target_os = "android"))]
    let access = room.access.clone();
    #[cfg(not(target_os = "android"))]
    let secure = access.is_some();
    #[cfg(not(target_os = "android"))]
    let prefix = if secure { "terralink-room-".to_string() } else { "scaffolding-mc-server-".into() };
    #[cfg(target_os = "android")]
    let prefix = "scaffolding-mc-server-".to_string();
    #[cfg(not(target_os = "android"))]
    let room_code = room.code.clone();
    #[cfg(not(target_os = "android"))]
    let pinned_host = if let Some(crate::controller::RoomAccess::Guest { code, identity }) = &access {
        let Some(state) = capture.try_capture() else { return };
        let state = state.into_slow();
        match pinned_room_host_at(&room_pins_file(), code, identity) {
            Ok(host) => host,
            Err(error) => {
                logging!("Room", @WARN "Cannot read room host pins: {:?}", error.kind());
                state.set(AppState::Exception { kind: ExceptionType::RoomHostTrustStoreUnavailable });
                return;
            }
        }
    } else {
        None
    };
    let mut args = compute_arguments(&room, public_servers);
    #[cfg(not(target_os = "android"))]
    if secure {
        args.push(Argument::HostName(Cow::Borrowed("terralink-secure-guest")));
    }
    args.push(Argument::DHCP);
    args.push(Argument::TcpWhitelist(0));
    args.push(Argument::UdpWhitelist(0));
    let easytier = easytier::create(args);
    let capture = {
        let Some(state) = capture.try_capture() else {
            return;
        };

        state.set(AppState::GuestStarting { room, easytier, difficulty: ConnectionDifficulty::Unknown })
    };

    let (scaffolding_port, host_ip, room_offer) = 'local_port: {
        #[cfg(not(target_os = "android"))]
        let mut forwards = std::collections::HashMap::new();
        let started = Instant::now();
        let budget = Duration::from_secs(90);
        let mut discovery_round = 0;
        let mut viable_route_seen = false;
        let mut nat_observed = false;
        while started.elapsed() < budget {
            let delay = match (discovery_round, viable_route_seen) {
                (0, _) => 0,
                (_, true) => 600,
                (1..=4, false) => 450,
                (5..=9, false) => 950,
                _ => 1500,
            };
            discovery_round += 1;
            if delay != 0 {
                thread::sleep(Duration::from_millis(delay).min(budget.saturating_sub(started.elapsed())));
                if started.elapsed() >= budget { break; }
            }

            let Some(state) = capture.try_capture() else {
                return;
            };
            let mut state = state.into_slow();
            let AppState::GuestStarting { easytier, difficulty, .. } = state.as_mut_ref() else {
                unreachable!();
            };
            if !easytier.is_alive() {
                state.set(AppState::Exception { kind: ExceptionType::GuestEasytierCrash });
                return;
            }

            let Some(players) = easytier.get_players() else {
                continue;
            };

            let local_nat = players.iter().find(|player| player.is_local)
                .map_or(crate::easytier::NatType::Unknown, |player| player.nat.clone());
            if !nat_observed && !matches!(local_nat, crate::easytier::NatType::Unknown) {
                nat_observed = true;
                logging!("Room", "Local NAT classification observed after {} ms: {local_nat:?}", started.elapsed().as_millis());
            }

            let mut candidates: Vec<(Ipv4Addr, u16, crate::easytier::NatType)> = players.iter().filter_map(|
                EasyTierMember { hostname, address, is_local, nat }
            | {
                if let Some(address) = address && !is_local && let Some(port) = advertised_port(hostname, &prefix)
                {
                    Some((*address, port, nat.clone()))
                } else {
                    None
                }
            }).collect();

            #[cfg(not(target_os = "android"))]
            if secure {
                candidates.sort_unstable_by_key(|(ip, port, _)| (*ip, *port));
                candidates.dedup_by_key(|(ip, port, _)| (*ip, *port));
                if candidates.len() > 4 {
                    logging!("Room", "Too many room discovery candidates");
                    state.set(AppState::Exception { kind: ExceptionType::RoomHostAmbiguous });
                    return;
                }

                if !viable_route_seen && !candidates.is_empty() {
                    viable_route_seen = true;
                    logging!("Room", "First candidate room route reported after {} ms", started.elapsed().as_millis());
                }
                let attempts = candidates.into_iter().filter_map(|(ip, port, nat)| {
                    let key = (ip, port);
                    let local = if let Some(&local) = forwards.get(&key) {
                        local
                    } else {
                        if forwards.len() >= 16 { return None; }
                        let local = PortRequest::Scaffolding.request();
                        if !easytier.add_port_forward(&[PortForward {
                            local: SocketAddrV4::new(Ipv4Addr::LOCALHOST, local).into(),
                            remote: SocketAddrV4::new(ip, port).into(),
                            proto: Proto::TCP,
                        }]) {
                            return None;
                        }
                        forwards.insert(key, local);
                        local
                    };
                    Some((local, nat))
                }).collect::<Vec<_>>();
                drop(state);

                let log_failures = discovery_round <= 3 || discovery_round % 5 == 0;
                match resolve_room_offer(&room_code, pinned_host.as_deref(), attempts, log_failures,
                    budget.saturating_sub(started.elapsed()), &capture) {
                    OfferResolution::Validated(offer, local_port, server_nat) => {
                        let Some(mut state) = capture.try_capture() else { return; };
                        let AppState::GuestStarting { difficulty, .. } = state.as_mut_ref() else { return; };
                        *difficulty = easytier::calc_conn_difficulty(&local_nat, &server_nat);
                        logging!("Room", "Verified room offer after {} ms; NAT {:?} -> {:?}", started.elapsed().as_millis(), local_nat, server_nat);
                        state.increase_shared();
                        break 'local_port (local_port, Ipv4Addr::UNSPECIFIED, Some(offer));
                    }
                    OfferResolution::Ambiguous => {
                        if let Some(state) = capture.try_capture() {
                            state.set(AppState::Exception { kind: ExceptionType::RoomHostAmbiguous });
                        }
                        return;
                    }
                    OfferResolution::HostChanged => {
                        if let Some(state) = capture.try_capture() {
                            state.set(AppState::Exception { kind: ExceptionType::RoomHostIdentityChanged });
                        }
                        return;
                    }
                    OfferResolution::Cancelled => return,
                    OfferResolution::NotFound => continue,
                }
            }

            let Some((server_address, server_port, server_nat)) = candidates.into_iter().next() else {
                continue;
            };

            logging!("RoomExperiment", "Scaffolding Server is at {}:{}", server_address, server_port);
            let local_port = PortRequest::Scaffolding.request();
            if !easytier.add_port_forward(&[PortForward {
                local: SocketAddrV4::new(Ipv4Addr::LOCALHOST, local_port).into(),
                remote: SocketAddrV4::new(server_address, server_port).into(),
                proto: Proto::TCP,
            }]) {
                logging!("RoomExperiment", "Cannot create a port-forward {} -> {} for Scaffolding Connection.", local_port, server_port);
                state.set(AppState::Exception { kind: ExceptionType::GuestEasytierCrash });
                return;
            };

            *difficulty = easytier::calc_conn_difficulty(&local_nat, &server_nat);
            logging!("RoomExperiment", "Current NAT status: {:?} -> {:?}, difficulty = {:?}", local_nat, server_nat, difficulty);
            state.increase_shared();

            break 'local_port (local_port, server_address, None);
        }

        logging!("RoomExperiment", "Cannot find scaffolding server.");
        let Some(state) = capture.try_capture() else {
            return;
        };
        state.set(AppState::Exception { kind: ExceptionType::PingHostFail });
        return;
    };

    fn fail(capture: AppStateCapture) {
        let Some(state) = capture.try_capture() else {
            return;
        };
        state.set(AppState::Exception { kind: ExceptionType::PingHostFail });
    }

    #[cfg(not(target_os = "android"))]
    if let (Some(crate::controller::RoomAccess::Guest { code, identity }), Some(offer)) = (access, room_offer) {
        {
            let Some(state) = capture.try_capture() else { return };
            let state = state.into_slow();
            match pinned_room_host_at(&room_pins_file(), &code, &identity) {
                Ok(Some(pinned)) if pinned != offer.host => {
                    logging!("RoomExperiment", "Room host identity changed for this invite code; refusing to continue.");
                    state.set(AppState::Exception { kind: ExceptionType::RoomHostIdentityChanged });
                    return;
                }
                Ok(_) => {}
                Err(error) => {
                    logging!("RoomExperiment", @WARN "Cannot read room host pins: {:?}", error.kind());
                    state.set(AppState::Exception { kind: ExceptionType::RoomHostTrustStoreUnavailable });
                    return;
                }
            }
        }
        start_secured_guest(scaffolding_port, capture, offer, code, identity, player.unwrap_or_default());
        return;
    }
    #[cfg(not(target_os = "android"))]
    let _ = room_offer;

    let mut session = 'session: {
        for attempt in 0..60 {
            if attempt > 0 {
                thread::sleep(Duration::from_secs(4));
            }
            {
                let Some(state) = capture.try_capture() else {
                    return;
                };
                let AppState::GuestStarting { easytier, .. } = state.as_ref() else {
                    unreachable!();
                };
                if !easytier.is_alive() {
                    state.set(AppState::Exception { kind: ExceptionType::GuestEasytierCrash });
                    return;
                }
            }

            if let Some(session) = open_room_control(scaffolding_port) {
                logging!("RoomExperiment", "Scaffolding Server has been verified.");
                break 'session session;
            }
        }

        logging!("RoomExperiment", "Cannot connect to scaffolding server.");
        fail(capture);
        return;
    };

    let Some(response) = session.send_sync(("c", "server_port"), |_| {}) else {
        fail(capture);
        return;
    };

    let port = if let PacketResponse::Ok { data } = response
        && data.len() == 2
    {
        let mut p = [0u8; 2];
        p.copy_from_slice(data.as_slice());
        u16::from_be_bytes(p)
    } else {
        fail(capture);
        return;
    };
    logging!("RoomExperiment", "MC server is at {}", port);

    let local_port = {
        let Some(state) = capture.try_capture() else {
            return;
        };
        let mut state = state.into_slow();
        let AppState::GuestStarting { easytier, .. } = state.as_mut_ref() else {
            unreachable!();
        };

        // To maximum compatibility, try to request the identical port.
        // If failed, use a dynamic free port instead.
        let local_port = PortRequest::request_specific(port).unwrap_or_else(|e| {
            logging!("RoomExperiment", "Unable to request shadow port {} on client: {:?}. Mods requiring UDP socket like SimpleVoiceChat may go wrong.", port, e);
            PortRequest::Minecraft.request()
        });

        if !easytier.add_port_forward(&{
            let locals = [
                SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, local_port).into(),
                SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, local_port, 0, 0).into(),
            ];
            let protos = [Proto::TCP, Proto::UDP];

            // TODO: Compute SIZE automatically.
            const SIZE: usize = 4;
            assert_eq!(locals.len() * protos.len(), SIZE);
            let mut forwards: [MaybeUninit<PortForward>; SIZE] = [const { MaybeUninit::uninit() }; _];
            for (i, local) in locals.into_iter().enumerate() {
                for (j, proto) in protos.iter().enumerate() {
                    forwards[i * 2 + j].write(PortForward {
                        remote: SocketAddrV4::new(host_ip, port).into(),
                        local,
                        proto: proto.clone(),
                    });
                }
            }
            // SAFETY: These two types are of the same size and all elements have been properly initialized.
            unsafe { transmute::<[MaybeUninit<PortForward>; SIZE], [PortForward; SIZE]>(forwards) }
        }) {
            logging!("RoomExperiment", "Cannot create a port-forward {} -> {} for MC Connection.", local_port, port);
            state.set(AppState::Exception { kind: ExceptionType::GuestEasytierCrash });
            return;
        } else {}

        local_port
    };

    if (0..8).any(|_| check_mc_conn(local_port)) {
        logging!("RoomExperiment", "Minecraft status received.");
    } else {
        logging!("RoomExperiment", "Minecraft status unavailable; keeping game forwarding active.");
    }

    let local_profile = ProfileSnapshot {
        machine_id: MACHINE_ID.to_string(),
        name: player.unwrap_or("Terracotta Anonymous Guest".to_string()),
        vendor: VENDOR.to_string(),
        kind: ProfileKind::LOCAL,
    }.into_profile();

    let capture = {
        let Some(state) = capture.try_capture() else {
            return;
        };
        state.replace(|state| {
            let AppState::GuestStarting { room, easytier, .. } = state else {
                unreachable!();
            };

            AppState::GuestOk {
                #[cfg(not(target_os = "android"))]
                secure: None,
                room,
                easytier,
                server: FakeServer::create(local_port, crate::MOTD),
                profiles: vec![local_profile.clone()],
            }
        })
    };

    thread::spawn(move || {
        let mut control = Some(session);
        let mut profile_revision = None;
        let mut attempts = 0;
        loop {
            thread::sleep(if control.is_some() { CONTROL_INTERVAL } else { CONTROL_RETRY_INTERVAL });
            {
                let Some(state) = capture.try_capture() else {
                    return;
                };
                let AppState::GuestOk { easytier, .. } = state.as_ref() else {
                    unreachable!();
                };
                if !easytier.is_alive() {
                    state.set(AppState::Exception { kind: ExceptionType::GuestEasytierCrash });
                    return;
                }
            }

            if control.is_none() {
                attempts += 1;
                control = open_room_control(scaffolding_port);
                profile_revision = None;
            }
            let Some(update) = control
                .as_mut()
                .and_then(|session| fetch_room_profiles(session, &local_profile, profile_revision))
            else {
                if attempts == CONTROL_RETRY_LIMIT {
                    logging!("RoomExperiment", "Room control recovery failed after {} attempts.", attempts);
                    fail(capture);
                    return;
                }
                if attempts == 0 {
                    logging!("RoomExperiment", "Room control interrupted. Reconnecting without closing game forwarding.");
                }
                control = None;
                continue;
            };

            let ProfileUpdate::Snapshot { revision, data } = update else {
                continue;
            };
            let Some(server_profiles) = parse_room_profiles(&data, &local_profile) else {
                if let Some(state) = capture.try_capture() {
                    state.set(AppState::Exception { kind: ExceptionType::ScaffoldingInvalidResponse });
                }
                return;
            };
            profile_revision = revision;
            if attempts > 0 {
                logging!("RoomExperiment", "Room control restored after {} attempt(s).", attempts);
                attempts = 0;
            }

            {
                let Some(mut state) = capture.try_capture() else {
                    return;
                };
                let AppState::GuestOk { easytier, profiles, .. } = state.as_mut_ref() else {
                    unreachable!();
                };
                if !easytier.is_alive() {
                    state.set(AppState::Exception { kind: ExceptionType::GuestEasytierCrash });
                    return;
                }

                let mut used = vec![false; server_profiles.len()];
                let mut changed = false;
                for i in (0..profiles.len()).rev() {
                    let profile = &mut profiles[i];
                    match profile.get_kind() {
                        ProfileKind::HOST => match server_profiles.binary_search_by_key(&profile.get_machine_id(), |p| p.get_machine_id()) {
                            Ok(index) if !used[index] && *server_profiles[index].get_kind() == ProfileKind::HOST => {
                                used[index] = true;
                                if profile.get_name() != server_profiles[index].get_name() {
                                    profile.set_name(server_profiles[index].get_name().to_string());
                                    changed = true;
                                }
                            }
                            _ => {
                                logging!("RoomExperiment", "API c:player_profiles_list invocation failed: Host Profile is consumed or invalid, machine_id may have conflict.");
                                state.set(AppState::Exception { kind: ExceptionType::ScaffoldingInvalidResponse });
                                return;
                            }
                        },
                        ProfileKind::LOCAL => {}
                        ProfileKind::GUEST => match server_profiles.binary_search_by_key(&profile.get_machine_id(), |p| p.get_machine_id()) {
                            Ok(index) if used[index] && *server_profiles[index].get_kind() == ProfileKind::GUEST => {
                                profiles.remove(i);
                                changed = true;
                            }
                            Ok(index) if *server_profiles[index].get_kind() == ProfileKind::GUEST => {
                                used[index] = true;
                                if profile.get_name() != server_profiles[index].get_name() {
                                    profile.set_name(server_profiles[index].get_name().to_string());
                                    changed = true;
                                }
                            }
                            Ok(_) => {
                                logging!("RoomExperiment", "API c:player_profiles_list invocation failed: Guest Profile type is changed, machine_id may have conflict.");
                                state.set(AppState::Exception { kind: ExceptionType::ScaffoldingInvalidResponse });
                                return;
                            }
                            Err(_) => {
                                profiles.remove(i);
                                changed = true;
                            }
                        },
                    }
                }

                let mut server_profiles = server_profiles;
                for i in (0..server_profiles.len()).rev() {
                    let profile = server_profiles.pop().unwrap();
                    if !used[i] && *profile.get_kind() != ProfileKind::LOCAL {
                        profiles.push(profile);
                        changed = true;
                    }
                }
                if changed {
                    state.increase_shared();
                }
            }
        }
    });
}

#[cfg(not(target_os = "android"))]
enum OfferResolution {
    Cancelled,
    HostChanged,
    Validated(crate::room_controller::Invitation, u16, crate::easytier::NatType),
    Ambiguous,
    NotFound,
}

#[cfg(not(target_os = "android"))]
fn room_pins_file() -> std::path::PathBuf {
    crate::APP_PATHS.config.join("pinned-hosts.json")
}

#[cfg(not(target_os = "android"))]
fn load_room_pins(file: &std::path::Path, identity: &crate::identity::LocalIdentity)
    -> std::io::Result<std::collections::BTreeMap<String, String>>
{
    use std::{collections::BTreeMap, io};

    if crate::paths::is_reparse_or_symlink(file) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let data = match std::fs::read_to_string(file) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    let stored: BTreeMap<String, String> = serde_json::from_str(&data).map_err(io::Error::other)?;
    let mut pins = BTreeMap::new();
    let mut migrated = false;
    for (key, host) in stored {
        let slot = if let Some(code) = canonical_code(&key) {
            migrated = true;
            identity.room_pin_slot(&code)
        } else {
            key
        };
        if pins.get(&slot).is_some_and(|existing| existing != &host) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "conflicting room host pins"));
        }
        pins.insert(slot, host);
    }
    if migrated {
        let bytes = serde_json::to_vec_pretty(&pins).map_err(io::Error::other)?;
        crate::paths::write_file_atomic(file, &bytes)?;
    }
    Ok(pins)
}

#[cfg(not(target_os = "android"))]
fn pinned_room_host_at(file: &std::path::Path, code: &str, identity: &crate::identity::LocalIdentity)
    -> std::io::Result<Option<String>>
{
    Ok(load_room_pins(file, identity)?.remove(&identity.room_pin_slot(code)))
}

#[cfg(not(target_os = "android"))]
fn pin_room_host_at(file: &std::path::Path, code: &str, host: &str, identity: &crate::identity::LocalIdentity)
    -> std::io::Result<()>
{
    let mut pins = load_room_pins(file, identity)?;
    let slot = identity.room_pin_slot(code);
    if let Some(pinned) = pins.get(&slot) {
        return if pinned == host {
            Ok(())
        } else {
            Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "room host pin changed"))
        };
    }
    pins.insert(slot, host.to_string());
    let bytes = serde_json::to_vec_pretty(&pins).map_err(std::io::Error::other)?;
    crate::paths::write_file_atomic(file, &bytes)
}

#[cfg(not(target_os = "android"))]
fn resolve_room_offer(
    code: &str,
    pinned_host: Option<&str>,
    candidates: Vec<(u16, crate::easytier::NatType)>,
    log_failures: bool,
    remaining: Duration,
    capture: &AppStateCapture,
) -> OfferResolution {
    crate::secure_room::runtime().block_on(race_room_offers(
        code, pinned_host, candidates, log_failures, remaining, || capture.can_capture(),
    ))
}

#[cfg(not(target_os = "android"))]
async fn race_room_offers(
    code: &str,
    pinned_host: Option<&str>,
    candidates: Vec<(u16, crate::easytier::NatType)>,
    log_failures: bool,
    remaining: Duration,
    current: impl Fn() -> bool,
) -> OfferResolution {
    use crate::secure_room::fetch_room_offer;
    use futures::{StreamExt, stream::FuturesUnordered};

    let timeout = remaining.min(Duration::from_secs(4));
    let mut replies: FuturesUnordered<_> = candidates.into_iter().map(|(port, nat)| async move {
        let started = Instant::now();
        let reply = tokio::time::timeout(timeout, fetch_room_offer(port)).await
            .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()));
        (port, nat, started.elapsed(), reply)
    }).collect();
    let mut check = tokio::time::interval(Duration::from_millis(200));
    let mut selected = None;
    let mut other_host = false;
    loop {
        let result = tokio::select! {
            _ = check.tick() => {
                if !current() { return OfferResolution::Cancelled; }
                continue;
            }
            response = replies.next() => response,
        };
        let Some((port, nat, elapsed, result)) = result else { break };
        let offer = match result {
            Ok(offer) => offer,
            Err(error) => {
                if log_failures {
                    logging!("Room", @WARN "Room offer request failed after {} ms: {:?}, socket error {:?}",
                        elapsed.as_millis(), error.kind(), error.raw_os_error());
                }
                continue;
            }
        };
        let invite = offer.invite;
        if invite.network_code != code || !invite.valid(crate::session::now_unix_secs())
            || invite.certificate().as_deref() != Some(offer.peer_certificate.as_slice())
        {
            logging!("Room", @WARN "Rejected an untrusted room offer");
            continue;
        }
        if let Some(pinned) = pinned_host {
            if pinned == invite.host {
                logging!("Room", "Pinned host offer verified after {} ms", elapsed.as_millis());
                return OfferResolution::Validated(invite, port, nat);
            }
            other_host = true;
            continue;
        }
        match &selected {
            Some(OfferResolution::Validated(first, _, _)) if first.host != invite.host => {
                logging!("Room", @WARN "Room code resolves to different hosts");
                return OfferResolution::Ambiguous;
            }
            None => {
                logging!("Room", "First signed room offer verified after {} ms", elapsed.as_millis());
                selected = Some(OfferResolution::Validated(invite, port, nat));
            }
            _ => {}
        }
    }
    selected.unwrap_or(if other_host { OfferResolution::HostChanged } else { OfferResolution::NotFound })
}

#[cfg(all(test, not(target_os = "android")))]
#[tokio::test]
async fn pinned_room_offer_recovers_from_a_reset_and_does_not_wait_for_a_stalled_path() {
    use crate::easytier::NatType;
    use tokio::net::TcpListener;

    let code = "A/AAAAAAAA0";
    let id = crate::identity::LocalIdentity::test_identity(115);
    let pin = id.public_key_hex.clone();
    let host = crate::secure_room::HostRoom::start(
        crate::room_controller::RoomConfig { name: "Offer fixture".into(), max_players: 2 },
        id, "Host".into(), code.into(), GameTarget::loopback(25565),
    ).unwrap();
    let reset = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let reset_port = reset.local_addr().unwrap().port();
    let reset_task = tokio::spawn(async move {
        let (socket, _) = reset.accept().await.unwrap();
        socket2::SockRef::from(&socket).set_linger(Some(Duration::ZERO)).unwrap();
    });
    let stalled = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let stalled_port = stalled.local_addr().unwrap().port();
    let stalled_task = tokio::spawn(async move {
        let _connection = stalled.accept().await.unwrap();
        std::future::pending::<()>().await;
    });
    let started = Instant::now();
    let selected = race_room_offers(
        code,
        Some(&pin),
        vec![(reset_port, NatType::Unknown)],
        false,
        Duration::from_secs(4),
        || true,
    ).await;
    assert!(matches!(selected, OfferResolution::NotFound));
    reset_task.await.unwrap();
    assert!(matches!(race_room_offers(code, Some(&pin), vec![(stalled_port, NatType::Unknown)],
        false, Duration::from_secs(4), || false).await, OfferResolution::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(4));
    let candidates = vec![(stalled_port, NatType::Unknown), (host.port, NatType::Unknown)];
    let pinned_start = Instant::now();
    let selected = race_room_offers(code, Some(&pin), candidates.clone(),
        false, Duration::from_secs(4), || true).await;
    let pinned_ms = pinned_start.elapsed().as_millis();
    assert!(matches!(selected, OfferResolution::Validated(_, port, _) if port == host.port));
    assert!(pinned_ms < 4000);
    let first_join_start = Instant::now();
    let unknown = race_room_offers(code, None, candidates,
        false, Duration::from_millis(900), || true).await;
    assert!(matches!(unknown, OfferResolution::Validated(_, port, _) if port == host.port));
    let first_join_ms = first_join_start.elapsed().as_millis();
    assert!(first_join_ms >= 850);
    eprintln!("Local offer fixture: pinned host selected in {pinned_ms} ms; first-join conflict window {first_join_ms} ms");
    stalled_task.abort();
}

#[cfg(not(target_os = "android"))]
fn closed_guest_state(state: &AppState, room_id: &str, notice: crate::secure_room::RoomNotice) -> AppState {
    use crate::secure_room::RoomNotice;
    if let AppState::GuestOk { secure: Some(guest), .. } = state {
        guest.stop(match notice {
            RoomNotice::Closed => "host closed room",
            RoomNotice::Kicked => "kicked by host",
            RoomNotice::GameEnded => "host game ended",
        });
    }
    logging!("Room", "Authenticated room termination: {notice:?}");
    AppState::RoomClosed { room_id: room_id.to_owned(), reason: notice }
}

#[cfg(not(target_os = "android"))]
fn start_secured_guest(port: u16, capture: AppStateCapture, invite: crate::room_controller::Invitation,
                       code: String, identity: crate::identity::LocalIdentity, player: String) {
    use crate::room_controller::Admission;
    use crate::secure_room::{GuestRoom, RemoteRoom, runtime};

    let start = Instant::now();
    let failed = |kind, capture: &AppStateCapture| {
        if let Some(state) = capture.try_capture() {
            logging!("room", @WARN "Join failed after {} ms: {:?}", start.elapsed().as_millis(), kind);
            state.set(AppState::Exception { kind });
        }
    };
    let remote = match RemoteRoom::new(port, &invite) {
        Ok(remote) => remote,
        Err(_) => { failed(ExceptionType::RoomAdmissionDenied, &capture); return; }
    };
    let (token, roster) = loop {
        if capture.try_capture().is_none() { return; }
        match runtime().block_on(remote.admit(&identity, &player, &invite)) {
            Ok(Admission::Granted { token, roster }) => break (token, roster),
            Ok(Admission::Pending) => {
                failed(ExceptionType::RoomAdmissionDenied, &capture);
                return;
            }
            Ok(Admission::Denied) => { failed(ExceptionType::RoomAdmissionDenied, &capture); return; }
            Ok(Admission::Full) => { failed(ExceptionType::RoomFull, &capture); return; }
            Ok(Admission::Expired) => { failed(ExceptionType::RoomInvitationExpired, &capture); return; }
            Ok(Admission::Closed) => { failed(ExceptionType::RoomClosedDuringJoin, &capture); return; }
            Err(_) if start.elapsed() >= Duration::from_secs(30) => {
                failed(ExceptionType::PingHostFail, &capture);
                return;
            }
            Err(_) => {}
        }
        if start.elapsed() >= Duration::from_secs(125) {
            failed(ExceptionType::RoomAdmissionDenied, &capture);
            return;
        }
        thread::sleep(CONTROL_RETRY_INTERVAL);
    };
    logging!("room", "Join completed, elapsed_ms={}", start.elapsed().as_millis());
    let (roster_wake, roster_refresh) = std::sync::mpsc::sync_channel(1);
    let (capture, close) = {
        let Some(state) = capture.try_capture() else {
            runtime().spawn(async move { remote.leave(token).await; });
            return;
        };
        let state = state.into_slow();
        if let Err(error) = pin_room_host_at(&room_pins_file(), &code, &invite.host, &identity) {
            logging!("RoomExperiment", @WARN "Cannot persist room host pin: {:?}", error.kind());
            state.set(AppState::Exception { kind: ExceptionType::RoomHostTrustStoreUnavailable });
            runtime().spawn(async move { remote.leave(token).await; });
            return;
        }
        let mut guest = match GuestRoom::start(remote.clone(), token.clone(), &roster, &identity.public_key_hex) {
            Ok(guest) => guest,
            Err(error) => {
                logging!("LAN", @WARN "Cannot prepare local guest proxy: {error}");
                state.set(AppState::Exception { kind: ExceptionType::GuestEasytierCrash });
                runtime().spawn(async move { remote.leave(token).await; });
                return;
            }
        };
        let local = guest.local_port;
        guest.roster_wake = Some(roster_wake);
        let close = roster.close_notice.then(|| guest.watch_close());
        guest.roster = Some(roster);
        let capture = state.replace(move |state| {
            let AppState::GuestStarting { room, easytier, .. } = state else { unreachable!() };
            AppState::GuestOk {
                secure: Some(guest), room, easytier,
                server: FakeServer::local_only(local),
                profiles: Vec::new(),
            }
        });
        (capture, close)
    };

    let mut failures = 0;
    let mut next_rtt_log = Instant::now();
    let mut poll_delay = Duration::ZERO;
    let mut next_request = Instant::now();
    loop {
        let _ = roster_refresh.recv_timeout(poll_delay);
        let delay = next_request.saturating_duration_since(Instant::now());
        let closed = if let Some(watch) = &close {
            watch.received.recv_timeout(delay).ok()
        } else {
            thread::sleep(delay);
            None
        };
        poll_delay = CONTROL_INTERVAL;
        if let Some(notice) = closed {
            if let Some(state) = capture.try_capture() {
                let closed = closed_guest_state(state.as_ref(), &invite.room_id, notice);
                state.set(closed);
            }
            return;
        }
        let nickname_update = {
            let Some(state) = capture.try_capture() else {
                runtime().spawn(async move { remote.leave(token).await; });
                return;
            };
            let AppState::GuestOk { secure: Some(guest), .. } = state.as_ref() else { return; };
            guest.nickname_update.clone()
        };
        next_request = Instant::now() + Duration::from_millis(200);
        let outcome = runtime().block_on(remote.timed_roster(&token, nickname_update.clone()));
        let closed = close.as_ref().and_then(|watch| {
            watch.received.try_recv().ok().or_else(|| {
                if matches!(outcome, Ok((None, _))) && capture.can_capture() {
                    let deadline = Instant::now() + Duration::from_secs(1);
                    runtime().block_on(remote.close_notice(&token)).or_else(|| {
                        watch.received.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok()
                    })
                } else {
                    None
                }
            })
        });
        let Some(mut state) = capture.try_capture() else {
            runtime().spawn(async move { remote.leave(token).await; });
            return;
        };
        if let Some(notice) = closed {
            let closed = closed_guest_state(state.as_ref(), &invite.room_id, notice);
            state.set(closed);
            return;
        }
        let AppState::GuestOk { easytier, secure: Some(guest), .. } = state.as_mut_ref() else { return };
        if !easytier.is_alive() {
            state.set(AppState::Exception { kind: ExceptionType::GuestEasytierCrash });
            return;
        }
        match outcome {
            Ok((Some(roster), rtt)) => {
                let nickname_confirmed = nickname_update.as_ref().is_some_and(|name| {
                    guest.nickname_update.as_ref() == Some(name)
                        && roster.members.iter().any(|player| player.id == identity.public_key_hex && &player.name == name)
                });
                if nickname_confirmed {
                    guest.nickname_update = None;
                }
                if failures > 0 {
                    logging!("room", "Room control recovered");
                }
                failures = 0;
                let sampled = Instant::now();
                if sampled >= next_rtt_log {
                    logging!("Net", "Room control RTT: {} ms", rtt.as_millis());
                    next_rtt_log = sampled + Duration::from_secs(60);
                }
                guest.host_rtt = Some((sampled, rtt));
                guest.sync_roster(&roster);
                let roster_changed = guest.roster.as_ref() != Some(&roster);
                if roster_changed {
                    logging!("Room", "Roster changed: {} member(s)", roster.members.len());
                    guest.roster = Some(roster);
                }
                if roster_changed || nickname_confirmed {
                    state.increase_shared();
                    crate::room_controller::LOCAL_ROSTER_CHANGED.send_replace(());
                }
            }
            Ok((None, _)) => { state.set(AppState::Exception { kind: ExceptionType::RoomAccessRevoked }); return; }
            Err(_) => {
                failures += 1;
                if failures == 1 {
                    guest.set_game_ready(Some(false));
                    logging!("Room", @WARN "Room control interrupted; pausing LAN discovery while existing game streams remain active");
                }
                if failures >= 6 {
                    logging!("Room", @WARN "Room control recovery expired");
                    state.set(AppState::Exception { kind: ExceptionType::PingHostRst });
                    return;
                }
            }
        }
    }
}

fn open_room_control(port: u16) -> Option<ClientSession> {
    const FINGERPRINT: [u8; 16] = [
        0x41, 0x57, 0x48, 0x44, 0x86, 0x37, 0x40, 0x59,
        0x57, 0x44, 0x92, 0x43, 0x96, 0x99, 0x85, 0x01,
    ];
    let mut session = ClientSession::open(IpAddr::V4(Ipv4Addr::LOCALHOST), port).ok()?;
    let PacketResponse::Ok { data } = session.send_sync(("c", "ping"), |body| {
        body.extend_from_slice(&FINGERPRINT);
    })? else {
        return None;
    };
    (data == FINGERPRINT).then_some(session)
}

enum ProfileUpdate {
    Unchanged,
    Snapshot { revision: Option<u32>, data: Vec<u8> },
}

fn fetch_room_profiles(
    session: &mut ClientSession,
    local: &Profile,
    known_revision: Option<u32>,
) -> Option<ProfileUpdate> {
    let PacketResponse::Ok { data } = session.send_sync(("c", "player_ping"), |body| {
        serde_json::to_writer(body, &json!({
            "machine_id": local.get_machine_id(),
            "name": local.get_name(),
            "vendor": local.get_vendor(),
            "profile_revision": known_revision,
        })).unwrap();
    })? else {
        return None;
    };

    if data.is_empty() {
        let PacketResponse::Ok { data } = session.send_sync(("c", "player_profiles_list"), |_| {})? else {
            return None;
        };
        return Some(ProfileUpdate::Snapshot { revision: None, data });
    }

    let (revision, snapshot) = data.split_first_chunk::<4>()?;
    let revision = u32::from_be_bytes(*revision);
    if snapshot.is_empty() {
        return (known_revision == Some(revision)).then_some(ProfileUpdate::Unchanged);
    }
    Some(ProfileUpdate::Snapshot { revision: Some(revision), data: snapshot.to_vec() })
}

fn parse_room_profiles(data: &[u8], local_profile: &Profile) -> Option<Vec<Profile>> {
    let mut host = false;
    let mut local = false;

    let mut server_players: Vec<Profile> = vec![];
    for item in serde_json::from_slice::<Value>(data).ok()?.as_array()? {
        let name = item.as_object()?.get("name")?.as_str()?;
        let machine_id = item.as_object()?.get("machine_id")?.as_str()?;
        let vendor = item.as_object()?.get("vendor")?.as_str()?;

        let kind = if machine_id == *MACHINE_ID {
            if local {
                logging!("RoomExperiment", "API c:player_profiles_list invocation failed: Multiple local player, machine_id may have conflicted.");
                return None;
            }
            local = true;

            ProfileKind::LOCAL
        } else {
            match item.as_object()?.get("kind")?.as_str()? {
                "HOST" if !host => {
                    host = true;
                    ProfileKind::HOST
                }
                "GUEST" => ProfileKind::GUEST,
                _ => return None,
            }
        };

        server_players.push(ProfileSnapshot {
            machine_id: machine_id.to_string(),
            name: name.to_string(),
            vendor: vendor.to_string(),
            kind,
        }.into_profile())
    }
    if !host {
        logging!("RoomExperiment", "API c:player_profiles_list invocation failed: No host detected.");
        return None;
    }
    if !local {
        server_players.push(local_profile.clone());
    }

    server_players.sort_by_cached_key(|profile| profile.get_machine_id().to_string());
    for profile in server_players.windows(2) {
        if profile[0].get_machine_id() == profile[1].get_machine_id() {
            logging!("RoomExperiment", "API c:player_profiles_list invocation failed: machine_id conflict.");
            return None;
        }
    }
    Some(server_players)
}

fn compute_arguments(room: &Room, public_servers: PublicServers) -> Vec<Argument> {
    static DEFAULT_ARGUMENTS: [Argument; 8] = [
        Argument::NoTun,
        Argument::Compression(Cow::Borrowed("zstd")),
        Argument::MultiThread,
        Argument::LatencyFirst,
        Argument::EnableKcpProxy,
        Argument::Listener {
            address: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into(),
            proto: Proto::UDP,
        },
        Argument::Listener {
            address: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into(),
            proto: Proto::TCP,
        },
        Argument::P2POnly
    ];

    let mut args: Vec<Argument> = Vec::with_capacity(32);
    args.extend_from_slice(&[
        Argument::NetworkName(Cow::Owned(room.network_name.clone())),
        Argument::NetworkSecret(Cow::Owned(room.network_secret.clone())),
    ]);

    for replay in public_servers {
        args.push(Argument::PublicServer(Cow::Owned(replay)));
    }

    args.extend_from_slice(&DEFAULT_ARGUMENTS);
    args
}

fn check_mc_conn(port: u16) -> bool {
    let start = Instant::now();
    if status::is_reachable(GameTarget::loopback(port).address) {
        return true;
    }

    thread::sleep(Duration::from_secs(5).saturating_sub(start.elapsed()));
    false
}

/// Host broadcast names end with `-{port}`, secure rooms include a room tag before the port
fn advertised_port(hostname: &str, prefix: &str) -> Option<u16> {
    let rest = hostname.strip_prefix(prefix)?;
    let port = rest.rsplit('-').next()?;
    u16::from_str(port).ok()
}

#[cfg(all(test, not(target_os = "android")))]
mod short_code_tests {
    use super::*;

    #[test]
    fn short_codes_round_trip_with_the_documented_format() {
        // 36-char alphabet allows `I` and `O`, unlike legacy Base34
        for code in ["K/7M2X9A4P", "R/8X2F4Q9Z", "B/A92H7M3C", "Z/ZZZZZZZZ", "I/1OO1OO11"] {
            let room = parse(code).unwrap_or_else(|| panic!("{code} must parse"));
            assert_eq!(room.code, code);
            assert_eq!(room.network_name, derive_network(code).0);
            assert_eq!(room.network_secret, derive_network(code).1);
            assert!(room.network_name.starts_with(CODE_NETWORK_NAME_PREFIX));
            assert_eq!(room.network_name.len(), CODE_NETWORK_NAME_PREFIX.len() + 32);
            assert_eq!(room.network_secret.len(), 64);
        }
    }

    #[test]
    fn short_codes_reject_malformed_input() {
        for raw in [
            "", "K7M2X9A4P", "K/7M2X9A4", "K/7M2X9A4PP", "1/7M2X9A4P",
            "K-7M2X9A4P", "K/7M2X9A4!", "K//7M2X9A4P", "TL1.anything",
            "K/7M2X9A4P额外", "k/7m2x9a4p!",
        ] {
            assert!(canonical_code(raw).is_none(), "{raw} must not parse");
        }
        assert_eq!(canonical_code(" k/7m2x9a4p ").as_deref(), Some("K/7M2X9A4P"));
    }

    #[test]
    fn different_codes_derive_isolated_networks() {
        let (name_a, secret_a) = derive_network("A/AAAAAAAA0");
        let (name_b, secret_b) = derive_network("A/AAAAAAA1");
        assert_ne!(name_a, name_b);
        assert_ne!(secret_a, secret_b);
    }

    #[test]
    fn generated_codes_are_always_valid() {
        for _ in 0..256 {
            let code = generate_code().unwrap();
            assert_eq!(code.len(), 10);
            assert_eq!(canonical_code(&code).as_deref(), Some(code.as_str()));
        }
    }

    #[test]
    fn sampling_rejects_out_of_range_bytes_without_bias() {
        // Unbiased cutoff for 36 chars is `256 - 256 % 36 = 252`, reject 252..=255
        let body = [0u8, 35, 36, 71, 106, 141, 176, 211, 246, 251, 252, 253, 254, 255, 1, 2];
        let mut position = 0;
        let mut draw = || {
            let byte = body.get(position).copied();
            if byte.is_some() {
                position += 1;
            }
            byte
        };
        let mut seen = Vec::new();
        while let Some(char) = sample_from_alphabet(CODE_BODY_ALPHABET, &mut draw) {
            seen.push(char as u8);
        }
        assert_eq!(seen, b"A9A9876549BC");
        assert_eq!(position, body.len());
        let mut exhausted: std::vec::IntoIter<u8> = Vec::new().into_iter();
        let mut draw = || exhausted.next();
        assert_eq!(sample_from_alphabet(CODE_BODY_ALPHABET, &mut draw), None);
    }

    #[test]
    fn hkdf_matches_rfc_5869_sha256_vectors() {
        let ikm = [0x0bu8; 22];
        let salt = [0x00u8, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c];
        let info = [0xf0u8, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9];

        let prk = hkdf_extract(&salt, &ikm);
        assert_eq!(hex::encode(prk), "077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5");
        let mut okm = [0u8; 42];
        hkdf_expand(&prk, &info, &mut okm);
        assert_eq!(hex::encode(okm), "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865");

        let prk = hkdf_extract(&[], &ikm);
        assert_eq!(hex::encode(prk), "19ef24a32c717b167f33a91d6f648bdf96596776afdb6377ac434c1c293ccb04");
        let mut okm = [0u8; 42];
        hkdf_expand(&prk, &[], &mut okm);
        assert_eq!(hex::encode(okm), "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d9d201395faa4b61a96c8");
    }

    #[test]
    fn advertised_hostnames_parse_their_trailing_port() {
        // Keep secure host broadcast as `terralink-room-{port}` so 32-byte truncation does not clip the port
        assert_eq!(advertised_port("terralink-room-13448", "terralink-room-"), Some(13448));
        assert_eq!(advertised_port("terralink-room-65535", "terralink-room-"), Some(65535));
        assert_eq!(advertised_port("scaffolding-mc-server-13448", "scaffolding-mc-server-"), Some(13448));
        // Guests and unrelated peers must not match host broadcasts
        assert_eq!(advertised_port("terralink-secure-guest", "terralink-room-"), None);
        assert_eq!(advertised_port("terralink-room-99999", "terralink-room-"), None);
        assert_eq!(advertised_port("other-host-1234", "terralink-room-"), None);
    }

    #[test]
    fn legacy_host_pins_migrate_without_storing_invites() {
        let dir = std::env::temp_dir().join(format!("terralink-pin-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("pinned-hosts.json");
        let identity = crate::identity::LocalIdentity::test_identity(31);
        let old_code = "A/AAAAAAA0";
        let new_code = "B/BBBBBBB1";
        let old_host = "ab".repeat(32);
        let new_host = "cd".repeat(32);

        assert_eq!(pinned_room_host_at(&file, old_code, &identity).unwrap(), None);
        std::fs::write(&file, serde_json::to_vec(&json!({ (old_code): old_host })).unwrap()).unwrap();
        assert_eq!(pinned_room_host_at(&file, old_code, &identity).unwrap().as_deref(), Some(old_host.as_str()));
        pin_room_host_at(&file, new_code, &new_host, &identity).unwrap();
        assert_eq!(pinned_room_host_at(&file, new_code, &identity).unwrap().as_deref(), Some(new_host.as_str()));
        let stored = std::fs::read_to_string(&file).unwrap();
        assert!(!stored.contains(old_code));
        assert!(!stored.contains(new_code));

        std::fs::write(&file, "not-json").unwrap();
        assert!(pin_room_host_at(&file, new_code, &new_host, &identity).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "not-json");

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
