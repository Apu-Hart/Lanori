use socket2::{Domain, Socket, Type};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
#[cfg(windows)]
use std::sync::Condvar;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::LAN_GROUP;

#[cfg(windows)]
pub(crate) use super::windows::HostSearch;

const READ_TIMEOUT: Duration = Duration::from_millis(250);
const INTERFACE_REFRESH: Duration = Duration::from_secs(4);
const ANNOUNCEMENT_EXPIRY: Duration = Duration::from_secs(5);
const MAX_PORTS: usize = 16;

#[derive(Clone)]
pub(crate) struct Announcement {
    pub(crate) port: u16,
    pub(crate) source: SocketAddr,
    pub(crate) payload: Arc<str>,
    seen: Instant,
    #[cfg(windows)]
    pub(crate) received: Instant,
}

type AnnouncedPorts = Arc<Announcements>;

#[derive(Default)]
struct Announcements {
    state: Mutex<AnnouncementState>,
    #[cfg(windows)]
    changed: Condvar,
}

#[derive(Default)]
struct AnnouncementState {
    packets: VecDeque<Announcement>,
    #[cfg(windows)]
    revision: u64,
}

pub struct MinecraftScanner {
    ports: AnnouncedPorts,
    _holder: Sender<()>,
}

impl MinecraftScanner {
    pub fn create(filter: fn(&str) -> bool) -> Self {
        let (tx, rx) = mpsc::channel();
        let ports = AnnouncedPorts::default();
        let output = ports.clone();
        thread::spawn(move || Self::run(rx, output, filter));
        Self { ports, _holder: tx }
    }

    fn run(signal: Receiver<()>, ports: AnnouncedPorts, filter: fn(&str) -> bool) {
        let mut last_error = None;
        let mut started = false;
        while let Err(mpsc::TryRecvError::Empty) = signal.try_recv() {
            let (phase, error) = match scanner_socket() {
                Ok(socket) => {
                    if !started {
                        logging!("LAN", "LAN receiver started for {LAN_GROUP}");
                        started = true;
                    }
                    match receive(&signal, &ports, &socket, filter) {
                        Ok(()) => return,
                        Err(error) => ("read", error),
                    }
                }
                Err(error) => ("bind", error),
            };
            let detail = (phase, error.kind(), error.raw_os_error());
            if last_error.replace(detail) != Some(detail) {
                logging!("LAN", @WARN "LAN receiver {phase} failed: {error}");
            }
            if !matches!(
                signal.recv_timeout(Duration::from_secs(1)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                return;
            }
        }
    }

    pub(crate) fn announcements(&self) -> Vec<Announcement> {
        let now = Instant::now();
        self.ports
            .state
            .lock()
            .unwrap()
            .packets
            .iter()
            .filter(|packet| now.saturating_duration_since(packet.seen) < ANNOUNCEMENT_EXPIRY)
            .cloned()
            .collect()
    }

    #[cfg(windows)]
    pub(crate) fn wait_for_change(&self, revision: &mut u64, timeout: Duration) -> bool {
        let state = self.ports.state.lock().unwrap();
        let (state, _) = self
            .ports
            .changed
            .wait_timeout_while(state, timeout, |state| state.revision == *revision)
            .unwrap();
        let changed = state.revision != *revision;
        *revision = state.revision;
        changed
    }

    #[cfg(test)]
    pub(crate) fn get_ports(&self) -> Vec<u16> {
        self.announcements()
            .into_iter()
            .map(|packet| packet.port)
            .collect()
    }
}

fn scanner_socket() -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    socket.set_reuse_address(true)?;
    #[cfg(windows)]
    socket.set_multicast_loop_v4(true)?;
    socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, LAN_GROUP.port()).into())?;
    socket.set_read_timeout(Some(READ_TIMEOUT))?;
    Ok(socket.into())
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Membership {
    index: u32,
    address: Ipv4Addr,
    physical: bool,
}

const DEFAULT_MEMBERSHIP: Membership = Membership {
    index: 0,
    address: Ipv4Addr::UNSPECIFIED,
    physical: false,
};

fn receive(
    signal: &Receiver<()>,
    ports: &AnnouncedPorts,
    socket: &UdpSocket,
    filter: fn(&str) -> bool,
) -> io::Result<()> {
    let mut local = HashSet::new();
    let mut requested = HashSet::new();
    let mut joined = HashMap::<Membership, Ipv4Addr>::new();
    let mut failures = HashMap::new();
    let mut interface_result = None;
    let mut reported_rejections = HashSet::new();
    let mut refresh = Instant::now();
    let mut buffer = [0; 8192];
    #[cfg(windows)]
    let mut forge = None;
    #[cfg(windows)]
    let mut forge_open_error = None;
    while let Err(mpsc::TryRecvError::Empty) = signal.try_recv() {
        let now = Instant::now();
        if now >= refresh {
            refresh = now + INTERFACE_REFRESH;
            #[cfg(windows)]
            {
                if forge.is_none() {
                    match ForgeReceiver::open() {
                        Ok(receiver) => forge = Some(receiver),
                        Err(error) => {
                            let detail = (error.kind(), error.raw_os_error());
                            if forge_open_error.replace(detail) != Some(detail) {
                                logging!("LAN", @DEBUG "Forge IPv6 LAN receiver unavailable: {error}");
                            }
                        }
                    }
                }
                if let Some(forge) = &mut forge {
                    forge.refresh();
                }
            }
            let (addresses, memberships, error) = receive_interfaces();
            let changed = local != addresses || requested != memberships;
            if changed || interface_result.as_ref() != Some(&error) {
                if let Some(reason) = &error {
                    logging!("LAN", @WARN "Network interface enumeration incomplete: {reason}");
                }
                logging!(
                    "LAN",
                    "Network interfaces enumerated for LAN reception ({} local IPv4 addresses, {} interface memberships)",
                    addresses.len(),
                    memberships.len()
                );
                interface_result = Some(error);
            }
            if changed {
                for (_, selector) in joined.drain() {
                    let _ = socket.leave_multicast_v4(LAN_GROUP.ip(), &selector);
                }
                failures.retain(|key, _| memberships.contains(key) || *key == DEFAULT_MEMBERSHIP);
                local = addresses;
                requested = memberships;
            }
            for &candidate in &requested {
                ensure_membership(socket, candidate, &mut joined, &mut failures);
            }
            if joined.keys().any(|key| key.physical)
                && interface_result.as_ref().is_some_and(Option::is_none)
            {
                if let Some(selector) = joined.remove(&DEFAULT_MEMBERSHIP) {
                    let _ = socket.leave_multicast_v4(LAN_GROUP.ip(), &selector);
                }
                failures.remove(&DEFAULT_MEMBERSHIP);
            } else {
                ensure_membership(socket, DEFAULT_MEMBERSHIP, &mut joined, &mut failures);
            }
        }

        #[cfg(windows)]
        if let Some(forge) = &mut forge {
            forge.receive(ports, filter, &mut buffer);
        }
        match socket.recv_from(&mut buffer) {
            Ok((length, SocketAddr::V4(source))) if local.contains(source.ip()) => {
                if !record_announcement(ports, &buffer[..length], source.into(), filter)
                    && reported_rejections.insert("invalid or excluded advertisement")
                {
                    logging!("LAN", @DEBUG "LAN announcement rejected: invalid or excluded advertisement");
                }
            }
            Ok(_) => {
                if reported_rejections.insert("sender address is not local") {
                    logging!("LAN", @DEBUG "LAN announcement rejected: sender address is not local");
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(error) if error.raw_os_error() == Some(10040) => {
                if reported_rejections.insert("oversized datagram") {
                    logging!("LAN", @DEBUG "LAN announcement rejected: oversized datagram (Windows error 10040)");
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

type MembershipFailures = HashMap<Membership, (io::ErrorKind, Option<i32>)>;

fn ensure_membership(
    socket: &UdpSocket,
    membership: Membership,
    joined: &mut HashMap<Membership, Ipv4Addr>,
    failures: &mut MembershipFailures,
) {
    if joined.contains_key(&membership) {
        return;
    }
    let index = membership.index;
    let address = membership.address;
    // Winsock treats 0/8 as an interface index, fall back to the adapter's IPv4 address
    let selector = if (1..(1 << 24)).contains(&index) {
        Ipv4Addr::from(index)
    } else {
        address
    };
    let result = match socket.join_multicast_v4(LAN_GROUP.ip(), &selector) {
        Ok(()) => Ok(selector),
        Err(_) if selector != address => socket
            .join_multicast_v4(LAN_GROUP.ip(), &address)
            .map(|()| address),
        Err(error) => Err(error),
    };
    match result {
        Ok(selector) => {
            joined.insert(membership, selector);
            failures.remove(&membership);
            let interface = if address.is_unspecified() {
                "system default"
            } else if address.is_loopback() {
                "loopback"
            } else if index == 0 {
                "IPv4 address"
            } else {
                "indexed IPv4"
            };
            logging!(
                "LAN",
                "Multicast membership joined on {interface} (interface index {index})"
            );
        }
        Err(error) => {
            let detail = (error.kind(), error.raw_os_error());
            if failures.insert(membership, detail) != Some(detail) {
                if cfg!(windows) && address.is_unspecified() && error.raw_os_error() == Some(10048)
                {
                    logging!("LAN", @DEBUG "System multicast route is already subscribed (Windows error 10048)");
                } else {
                    logging!("LAN", @WARN "Multicast membership failed (interface index {index}, default {}): {error}", address.is_unspecified());
                }
            }
        }
    }
}

fn record_announcement(
    ports: &AnnouncedPorts,
    data: &[u8],
    source: SocketAddr,
    filter: fn(&str) -> bool,
) -> bool {
    let Ok(payload) = std::str::from_utf8(data) else {
        return false;
    };
    let Some((motd, port)) = lan_fields(payload) else {
        return false;
    };
    if !filter(motd) {
        return false;
    }

    let mut state = ports.state.lock().unwrap();
    let recent = &mut state.packets;
    let now = Instant::now();
    recent.retain(|packet| now.saturating_duration_since(packet.seen) < ANNOUNCEMENT_EXPIRY);
    if let Some(packet) = recent
        .iter_mut()
        .find(|packet| packet.port == port && packet.source == source)
    {
        packet.seen = now;
        if packet.payload.as_ref() == payload {
            return true;
        }
        packet.payload = Arc::from(payload);
        #[cfg(windows)]
        {
            packet.received = now;
        }
    } else {
        recent.push_front(Announcement {
            port,
            source,
            payload: Arc::from(payload),
            seen: now,
            #[cfg(windows)]
            received: now,
        });
        recent.truncate(MAX_PORTS);
        logging!(
            "LAN",
            "Host announcement received for local game port {port} ({})",
            if source.is_ipv6() { "IPv6" } else { "IPv4" }
        );
    }
    #[cfg(windows)]
    {
        state.revision = state.revision.wrapping_add(1);
        ports.changed.notify_one();
    }
    true
}

#[cfg(windows)]
struct ForgeReceiver {
    socket: UdpSocket,
    local: HashSet<std::net::Ipv6Addr>,
    joined: HashSet<u32>,
    failures: HashMap<u32, Option<i32>>,
    interface_error: Option<i32>,
    receive_error: Option<i32>,
    rejected: bool,
}

#[cfg(windows)]
impl ForgeReceiver {
    fn open() -> io::Result<Self> {
        use std::net::Ipv6Addr;

        let socket = Socket::new(Domain::IPV6, Type::DGRAM, None)?;
        socket.set_only_v6(true)?;
        socket.set_reuse_address(true)?;
        socket.set_multicast_loop_v6(true)?;
        let address = SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), super::FORGE_LAN_GROUP.port());
        socket.bind(&address.into())?;
        socket.set_nonblocking(true)?;
        logging!("LAN", @DEBUG "Forge IPv6 LAN receiver opened for {}", super::FORGE_LAN_GROUP);
        Ok(Self {
            socket: socket.into(),
            local: HashSet::from([Ipv6Addr::LOCALHOST]),
            joined: HashSet::new(),
            failures: HashMap::new(),
            interface_error: None,
            receive_error: None,
            rejected: false,
        })
    }

    fn refresh(&mut self) {
        use std::net::Ipv6Addr;

        let adapters = match crate::net::egress::multicast_adapters_v6() {
            Ok(adapters) => {
                self.interface_error = None;
                adapters
            }
            Err(error) => {
                let code = error.raw_os_error();
                if self.interface_error != code {
                    logging!("LAN", @DEBUG "Cannot enumerate Forge IPv6 LAN interfaces: {error}");
                    self.interface_error = code;
                }
                return;
            }
        };
        self.local.clear();
        self.local.insert(Ipv6Addr::LOCALHOST);
        let mut indices = HashSet::new();
        for adapter in adapters {
            if adapter.index != 0 && !adapter.ipv6s.is_empty() {
                indices.insert(adapter.index);
                self.local.extend(adapter.ipv6s);
            }
        }
        let group = super::FORGE_LAN_GROUP.ip();
        self.joined.retain(|index| {
            let keep = indices.contains(index);
            if !keep {
                let _ = self.socket.leave_multicast_v6(group, *index);
            }
            keep
        });
        self.failures.retain(|index, _| indices.contains(index));
        for index in indices {
            if self.joined.contains(&index) {
                continue;
            }
            match self.socket.join_multicast_v6(group, index) {
                Ok(()) => {
                    self.joined.insert(index);
                    self.failures.remove(&index);
                    logging!("LAN", @DEBUG "Forge IPv6 LAN multicast membership joined (interface {index})");
                }
                Err(error) => {
                    let code = error.raw_os_error();
                    if self.failures.insert(index, code) != Some(code) {
                        logging!("LAN", @DEBUG "Forge IPv6 LAN multicast membership failed (interface {index}): {error}");
                    }
                }
            }
        }
    }

    fn receive(&mut self, ports: &AnnouncedPorts, filter: fn(&str) -> bool, buffer: &mut [u8]) {
        for _ in 0..16 {
            match self.socket.recv_from(buffer) {
                Ok((length, source)) => {
                    self.receive_error = None;
                    let local = matches!(source.ip(), IpAddr::V6(ip) if self.local.contains(&ip));
                    let accepted =
                        local && record_announcement(ports, &buffer[..length], source, filter);
                    if !accepted && !self.rejected {
                        logging!("LAN", @DEBUG "Forge IPv6 LAN announcement rejected");
                    }
                    self.rejected = !accepted;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => {
                    let code = error.raw_os_error();
                    if self.receive_error != code {
                        logging!("LAN", @DEBUG "Forge IPv6 LAN receive failed: {error}");
                        self.receive_error = code;
                    }
                    break;
                }
            }
        }
    }
}

fn receive_interfaces() -> (HashSet<Ipv4Addr>, HashSet<Membership>, Option<String>) {
    let loopback = Membership {
        index: 0,
        address: Ipv4Addr::LOCALHOST,
        physical: false,
    };
    let mut local = HashSet::from([loopback.address]);
    let mut memberships = HashSet::new();
    let mut diagnostic = None;

    // Windows enumerates adapters by index, keep all local addresses for source validation
    #[cfg(windows)]
    match crate::net::egress::multicast_adapters() {
        Ok(adapters) => {
            use crate::net::egress::InterfaceKind;
            for adapter in adapters {
                local.extend(adapter.ipv4s.iter().copied().filter(usable_source));
                let address = adapter
                    .primary_ipv4()
                    .or_else(|| adapter.ipv4s.iter().copied().find(usable_source));
                if let Some(address) = address {
                    memberships.insert(Membership {
                        index: adapter.index,
                        address,
                        physical: matches!(
                            adapter.kind,
                            InterfaceKind::Ethernet | InterfaceKind::Wifi
                        ),
                    });
                }
            }
        }
        Err(error) => diagnostic = Some(error.to_string()),
    }

    match local_ip_address::list_afinet_netifas() {
        Ok(interfaces) => {
            let use_addresses = memberships.is_empty();
            let mut assigned = HashSet::new();
            for (name, address) in interfaces {
                if let IpAddr::V4(ip) = address
                    && usable_source(&ip)
                {
                    local.insert(ip);
                    if use_addresses && !ip.is_loopback() && assigned.insert(name) {
                        memberships.insert(Membership {
                            index: 0,
                            address: ip,
                            physical: !cfg!(windows),
                        });
                    }
                }
            }
        }
        Err(error) if memberships.is_empty() => {
            diagnostic.get_or_insert_with(|| error.to_string());
        }
        Err(_) => {}
    }
    if !memberships.iter().any(|key| key.address.is_loopback()) {
        memberships.insert(loopback);
    }
    (local, memberships, diagnostic)
}

fn usable_source(ip: &Ipv4Addr) -> bool {
    !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast()
}

#[cfg(not(windows))]
#[derive(Default)]
pub(crate) struct HostSearch;

#[cfg(not(windows))]
impl HostSearch {
    pub(crate) fn find(
        &mut self,
        announcements: &[Announcement],
        _previous: Option<super::GameTarget>,
    ) -> Option<super::GameTarget> {
        announcements
            .iter()
            .map(|packet| super::GameTarget::loopback(packet.port))
            .find(|game| cfg!(target_os = "android") || super::status::is_reachable(game.address))
    }
}

pub(crate) fn lan_fields(payload: &str) -> Option<(&str, u16)> {
    if payload.len() > 1024 || payload.contains('\0') {
        return None;
    }
    let payload = payload.strip_prefix("[MOTD]")?;
    let (motd, address) = payload.split_once("[/MOTD][AD]")?;
    let address = address.strip_suffix("[/AD]")?;
    if motd.contains("[/MOTD]")
        || address.is_empty()
        || !address.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let port = address.parse().ok().filter(|&port| port != 0)?;
    Some((motd, port))
}

#[cfg(test)]
fn parse_announcement(data: &[u8], filter: fn(&str) -> bool) -> Option<u16> {
    let (motd, port) = lan_fields(std::str::from_utf8(data).ok()?)?;
    filter(motd).then_some(port)
}

#[cfg(test)]
mod tests {
    use super::parse_announcement;

    #[test]
    fn lan_announcement_accepts_random_and_custom_ports() {
        for port in [1, 49287, 65535] {
            let packet = format!("[MOTD]一个世界[/MOTD][AD]{port}[/AD]");
            assert_eq!(parse_announcement(packet.as_bytes(), |_| true), Some(port));
        }
        assert_eq!(
            parse_announcement(b"[MOTD][/MOTD][AD]42567[/AD]", |_| true),
            Some(42567)
        );
    }

    #[test]
    fn lan_announcement_rejects_invalid_addresses_and_own_motd() {
        for value in ["0", "65536", "-1", "+1200", "localhost:52137", " 52137", ""] {
            let packet = format!("[MOTD]world[/MOTD][AD]{value}[/AD]");
            assert_eq!(parse_announcement(packet.as_bytes(), |_| true), None);
        }
        assert_eq!(
            parse_announcement(b"[/MOTD][MOTD]world[AD]52137[/AD]", |_| true),
            None
        );
        assert_eq!(
            parse_announcement(b"[MOTD]ignored[/MOTD][AD]52137[/AD]", |motd| motd
                != "ignored"),
            None
        );
    }
}
