use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};

use super::LAN_GROUP as GROUP;

// v0.4.8 excludes this exact advertisement when looking for a real Minecraft world.
pub(crate) const JOIN_MOTD: &str = "§a点击加入房间";

pub(crate) fn is_proxy_motd(motd: &str) -> bool {
    let text = motd.strip_prefix("§e").or_else(|| motd.strip_prefix("§a")).unwrap_or(motd);
    matches!(text, "Lanori-双击加入房间" | "TerraLink-双击加入房间" | "TerraLink-点击加入房间" | "点击加入房间")
}

#[cfg(test)]
#[test]
fn proxy_motds_are_recognized_without_hiding_regular_worlds() {
    for motd in [JOIN_MOTD, "§eTerraLink-点击加入房间", "§eLanori-双击加入房间", "TerraLink-双击加入房间"] {
        assert!(is_proxy_motd(motd));
    }
    let v048_excludes = |motd| matches!(motd, "§eTerraLink-点击加入房间" | "§a点击加入房间");
    assert!(v048_excludes(JOIN_MOTD));
    assert!(!is_proxy_motd("§e一起玩 Minecraft"));
}

pub(crate) const ANNOUNCE_INTERVAL: Duration = Duration::from_millis(1500);
const INTERFACE_REFRESH: Duration = Duration::from_secs(1);
const STATS_INTERVAL: Duration = Duration::from_secs(60);
const MAX_INTERFACE_LISTENERS: usize = 16;

pub(crate) fn endpoint_label(address: SocketAddr) -> String {
    match address.ip() {
        ip if ip.is_loopback() => address.to_string(),
        IpAddr::V4(_) => format!("IPv4 local interface port {}", address.port()),
        IpAddr::V6(_) => format!("IPv6 local interface port {}", address.port()),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Interface {
    index: u32,
    ip: IpAddr,
}

fn route_address() -> io::Result<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect(GROUP)?;
    match socket.local_addr()? {
        SocketAddr::V4(addr) if usable(addr.ip()) => Ok(*addr.ip()),
        _ => Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "No IPv4 multicast route",
        )),
    }
}

fn usable(ip: &Ipv4Addr) -> bool {
    !ip.is_unspecified() && !ip.is_loopback() && !ip.is_multicast()
}

#[cfg(windows)]
fn interfaces(memberships: &[u32]) -> io::Result<Vec<Interface>> {
    use crate::net::egress::{InterfaceKind, multicast_adapters};

    let route = route_address().ok();
    let mut adapters = multicast_adapters()?;
    let loopback = Interface {
        index: adapters
            .iter()
            .find(|adapter| adapter.kind == InterfaceKind::Loopback)
            .map_or(0, |adapter| adapter.index),
        ip: Ipv4Addr::LOCALHOST.into(),
    };

    adapters.retain(|adapter| {
        adapter.kind != InterfaceKind::Loopback && memberships.contains(&adapter.index)
    });
    adapters.sort_by_key(|adapter| {
        let system_route = route.is_some_and(|ip| adapter.ipv4s.contains(&ip));
        let physical = matches!(adapter.kind, InterfaceKind::Ethernet | InterfaceKind::Wifi);
        (!system_route, !physical, adapter.metric, adapter.index)
    });

    let mut selected = Vec::new();
    if memberships.contains(&loopback.index) {
        selected.push(loopback);
    }
    for adapter in adapters {
        let ip = route
            .filter(|ip| adapter.ipv4s.contains(ip))
            .or_else(|| adapter.primary_ipv4())
            .or_else(|| adapter.ipv4s.iter().copied().find(usable));
        if let Some(ip) = ip.filter(usable)
            && !selected.iter().any(|interface| interface.ip == ip)
        {
            selected.push(Interface {
                index: adapter.index,
                ip: ip.into(),
            });
        }
    }
    if !selected.contains(&loopback) {
        selected.push(loopback);
    }
    Ok(selected)
}

#[cfg(windows)]
fn forge_interfaces(memberships: &[u32]) -> Vec<Interface> {
    use crate::net::egress::{InterfaceKind, multicast_adapters_v6};
    use std::net::Ipv6Addr;

    let mut adapters = multicast_adapters_v6().unwrap_or_default();
    adapters.retain(|adapter| adapter.index != 0 && memberships.contains(&adapter.index));
    adapters.sort_by_key(|adapter| {
        let physical = matches!(adapter.kind, InterfaceKind::Ethernet | InterfaceKind::Wifi);
        (
            adapter.kind != InterfaceKind::Loopback,
            !physical,
            adapter.metric,
            adapter.index,
        )
    });

    let mut selected = Vec::new();
    for adapter in adapters {
        // Forge formats LAN addresses without an IPv6 zone ID
        if let Some(ip) = adapter.ipv6s.into_iter().find(|ip| {
            !ip.is_unicast_link_local()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && ip.to_ipv4_mapped().is_none()
        }) && !selected
            .iter()
            .any(|interface: &Interface| interface.ip == ip)
        {
            selected.push(Interface {
                index: adapter.index,
                ip: ip.into(),
            });
        }
    }
    if !selected.iter().any(|interface| interface.ip.is_loopback()) {
        selected.push(Interface {
            index: 0,
            ip: Ipv6Addr::LOCALHOST.into(),
        });
    }
    selected
}

#[cfg(windows)]
fn windows_memberships(group: IpAddr) -> io::Result<Vec<u32>> {
    use winapi::shared::netioapi::{FreeMibTable, GetMulticastIpAddressTable};
    use winapi::shared::ws2def::{AF_INET, AF_INET6};

    let family = if group.is_ipv4() { AF_INET } else { AF_INET6 } as u16;
    let mut table = std::ptr::null_mut();
    let status = unsafe { GetMulticastIpAddressTable(family, &mut table) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let Some(header) = (unsafe { table.as_ref() }) else {
        return Ok(Vec::new());
    };
    // Winsock owns the variable-length table until `FreeMibTable`
    let rows = unsafe {
        std::slice::from_raw_parts(
            std::ptr::addr_of!((*table).Table).cast(),
            header.NumEntries as usize,
        )
    };
    let indices = rows
        .iter()
        .filter_map(
            |row: &winapi::shared::netioapi::MIB_MULTICASTIPADDRESS_ROW| {
                if unsafe { *row.Address.si_family() } != family {
                    return None;
                }
                let matches = match group {
                    IpAddr::V4(ip) => {
                        let addr = unsafe { row.Address.Ipv4() };
                        unsafe { *addr.sin_addr.S_un.S_addr() == u32::from_ne_bytes(ip.octets()) }
                    }
                    IpAddr::V6(ip) => {
                        let addr = unsafe { row.Address.Ipv6() };
                        unsafe { *addr.sin6_addr.u.Byte() == ip.octets() }
                    }
                };
                matches.then_some(row.InterfaceIndex)
            },
        )
        .collect();
    unsafe { FreeMibTable(table.cast()) };
    Ok(indices)
}

#[cfg(not(windows))]
fn interfaces() -> io::Result<Vec<Interface>> {
    let mut selected = Vec::with_capacity(2);
    if let Ok(ip) = route_address() {
        selected.push(Interface {
            index: 0,
            ip: ip.into(),
        });
    }
    selected.push(Interface {
        index: 0,
        ip: Ipv4Addr::LOCALHOST.into(),
    });
    Ok(selected)
}

type SocketError = (io::ErrorKind, Option<i32>);

fn socket_error(error: &io::Error) -> SocketError {
    (error.kind(), error.raw_os_error())
}

#[derive(Default)]
struct SendStatus {
    error: Option<SocketError>,
    announced: bool,
}

impl SendStatus {
    fn send(
        &mut self,
        sender: &UdpSocket,
        packet: &[u8],
        target: SocketAddr,
        session: u64,
        interface: Interface,
    ) -> bool {
        let index = interface.index;
        let family = if interface.ip.is_ipv6() { "IPv6" } else { "IPv4" };
        match sender.send_to(packet, target) {
            Ok(_) => {
                let recovered = self.error.take().is_some();
                if !self.announced || recovered {
                    logging!("LAN", @DEBUG "Session {session}: Guest local advertisement sent ({family}, interface {index}, OS accepted; delivery unverified)");
                }
                self.announced = true;
                true
            }
            Err(error) => {
                let detail = socket_error(&error);
                if self.error.replace(detail) != Some(detail) {
                    logging!("LAN", @WARN "Session {session}: LAN announcement send failed ({family}, interface {index}): {:?}, socket error {:?}", detail.0, detail.1);
                }
                false
            }
        }
    }
}

struct Endpoint {
    interface: Interface,
    listener: Option<TcpListener>,
    bound: SocketAddr,
    advertising: bool,
    packet: String,
    sender: UdpSocket,
    multicast: SendStatus,
    #[cfg(windows)]
    local: SendStatus,
    multicast_configured: bool,
    multicast_error: Option<SocketError>,
}

impl Endpoint {
    fn bind(interface: Interface, primary: SocketAddr, session: u64) -> io::Result<Self> {
        let address = SocketAddr::new(interface.ip, primary.port());
        let listener = if address == primary {
            None
        } else {
            let socket = socket2::Socket::new(socket2::Domain::for_address(address), socket2::Type::STREAM, None)?;
            if address.is_ipv6() {
                socket.set_only_v6(true)?;
            }
            socket.bind(&address.into())?;
            socket.listen(128)?;
            socket.set_nonblocking(true)?;
            Some(TcpListener::from_std(socket.into())?)
        };
        let bound = listener.as_ref().map_or(Ok(primary), TcpListener::local_addr)?;
        let sender = UdpSocket::bind((bound.ip(), 0))?;
        sender.set_nonblocking(true)?;
        let packet = format!("[MOTD]{JOIN_MOTD}[/MOTD][AD]{}[/AD]", bound.port());
        logging!("LAN", @DEBUG "Session {session}: LAN endpoint ready on interface {}, TCP proxy {}", interface.index, endpoint_label(bound));
        Ok(Self {
            interface,
            listener,
            bound,
            advertising: false,
            packet,
            sender,
            multicast: SendStatus::default(),
            #[cfg(windows)]
            local: SendStatus::default(),
            multicast_configured: false,
            multicast_error: None,
        })
    }

    fn configure_multicast(&mut self, session: u64) {
        if self.multicast_configured {
            return;
        }
        let Interface { index, ip } = self.interface;
        if ip.is_ipv6() && index == 0 {
            return;
        }
        match self.set_multicast_options() {
            Ok(()) => {
                self.multicast_configured = true;
                self.multicast_error = None;
                let loopback = if cfg!(windows) {
                    "controlled by the receiving socket on Windows"
                } else {
                    "enabled on the sender"
                };
                logging!("LAN", @DEBUG "Session {session}: LAN multicast configured (interface {index}, TTL 0, loopback {loopback})");
            }
            Err(error) => {
                let detail = socket_error(&error);
                if self.multicast_error.replace(detail) != Some(detail) {
                    logging!("LAN", @WARN "Session {session}: cannot configure LAN multicast (interface {index}): {:?}, socket error {:?}", detail.0, detail.1);
                }
            }
        }
    }

    fn set_multicast_options(&self) -> io::Result<()> {
        let Interface { index, ip } = self.interface;
        let socket = socket2::SockRef::from(&self.sender);
        let IpAddr::V4(ip) = ip else {
            socket.set_multicast_if_v6(index)?;
            return socket.set_multicast_hops_v6(0);
        };
        // Winsock treats 0/8 selectors as interface indices
        let outgoing = if cfg!(windows) && (1..(1 << 24)).contains(&index) {
            Ipv4Addr::from(index)
        } else {
            ip
        };
        match socket.set_multicast_if_v4(&outgoing) {
            Err(_) if outgoing != ip => socket.set_multicast_if_v4(&ip)?,
            result => result?,
        }
        // Winsock applies `IP_MULTICAST_LOOP` on the receiver
        #[cfg(not(windows))]
        self.sender.set_multicast_loop_v4(true)?;
        self.sender.set_multicast_ttl_v4(0)
    }

    fn group(&self) -> SocketAddr {
        #[cfg(windows)]
        if self.interface.ip.is_ipv6() {
            return super::FORGE_LAN_GROUP.into();
        }
        GROUP.into()
    }
}

pub(crate) struct Advertisements {
    session: u64,
    primary: SocketAddr,
    #[cfg(windows)]
    receiver_v6: bool,
    endpoints: Vec<Endpoint>,
    bind_errors: HashMap<Interface, SocketError>,
    interface_error: Option<SocketError>,
    #[cfg(windows)]
    membership_error: Option<SocketError>,
    #[cfg(windows)]
    receiver_status: String,
    next_refresh: Instant,
    next_stats: Instant,
    started: Instant,
    first_send: bool,
    sent: u64,
    #[cfg(windows)]
    local_sent: u64,
}

impl Advertisements {
    pub(crate) fn new(session: u64, primary: SocketAddr) -> Self {
        let now = Instant::now();
        Self {
            session,
            primary,
            #[cfg(windows)]
            receiver_v6: false,
            endpoints: Vec::new(),
            bind_errors: HashMap::new(),
            interface_error: None,
            #[cfg(windows)]
            membership_error: None,
            #[cfg(windows)]
            receiver_status: String::new(),
            next_refresh: now,
            next_stats: now + STATS_INTERVAL,
            started: now,
            first_send: false,
            sent: 0,
            #[cfg(windows)]
            local_sent: 0,
        }
    }

    pub(crate) fn announce_now(&mut self) {
        self.next_refresh = Instant::now();
        self.announce();
    }

    pub(crate) fn pause(&mut self) {
        // Minecraft may stop discovering as soon as it starts a TCP connection
        for endpoint in &mut self.endpoints {
            endpoint.advertising = false;
        }
    }

    pub(crate) fn announce(&mut self) {
        let now = Instant::now();
        if now >= self.next_refresh {
            self.next_refresh = now + INTERFACE_REFRESH;
            self.refresh();
        }
        let session = self.session;
        let mut delivered_to_os = false;
        for endpoint in self.endpoints.iter_mut().filter(|endpoint| endpoint.advertising) {
            let group = endpoint.group();
            if endpoint.multicast_configured
                && endpoint.multicast.send(
                    &endpoint.sender,
                    endpoint.packet.as_bytes(),
                    group,
                    session,
                    endpoint.interface,
                )
            {
                self.sent += 1;
                delivered_to_os = true;
            }
            #[cfg(windows)]
            {
                // Vanilla keys LAN entries by source IP and AD port, so both sends merge into one entry
                let local_target = SocketAddr::new(endpoint.interface.ip, GROUP.port());
                if endpoint.local.send(
                    &endpoint.sender,
                    endpoint.packet.as_bytes(),
                    local_target,
                    session,
                    endpoint.interface,
                ) {
                    self.local_sent += 1;
                    delivered_to_os = true;
                }
            }
        }
        if delivered_to_os && !self.first_send {
            self.first_send = true;
            logging!("LAN", @DEBUG "Session {session}: First LAN discovery elapsed to local UDP send: {} ms (Minecraft receipt unverified)", self.started.elapsed().as_millis());
        }
        if now >= self.next_stats {
            self.next_stats = now + STATS_INTERVAL;
            logging!("LAN", @DEBUG "Session {session}: {} multicast sends accepted by OS; {} bound interface(s)", self.sent, self.endpoints.len());
            #[cfg(windows)]
            logging!("LAN", @DEBUG "Session {session}: {} local LAN sends accepted by OS; delivery unverified", self.local_sent);
        }
    }

    #[cfg(windows)]
    fn memberships(&mut self) -> Vec<u32> {
        let session = self.session;
        match windows_memberships((*GROUP.ip()).into()) {
            Ok(indices) => {
                if self.membership_error.take().is_some() {
                    logging!("LAN", @DEBUG "Session {session}: LAN multicast membership lookup recovered");
                }
                indices
            }
            Err(error) => {
                let detail = socket_error(&error);
                if self.membership_error.replace(detail) != Some(detail) {
                    logging!("LAN", @WARN "Session {session}: cannot query LAN multicast memberships: {error}");
                }
                Vec::new()
            }
        }
    }

    fn refresh(&mut self) {
        let session = self.session;
        #[cfg(windows)]
        let candidates = {
            let (mut status, minecraft_v6) = crate::mc::windows::lan_receiver_status();
            let forge = match windows_memberships((*super::FORGE_LAN_GROUP.ip()).into()) {
                Ok(indices) => {
                    status.push_str(&format!("; Forge IPv6 group interfaces {}", indices.len()));
                    indices
                }
                Err(error) => {
                    status.push_str(&format!("; Forge IPv6 group lookup failed: {error}"));
                    Vec::new()
                }
            };
            if status != self.receiver_status {
                logging!("LAN", @DEBUG "Session {session}: {status}; packet delivery remains unverified");
                self.receiver_status = status;
            }
            if let Some(ipv6) = minecraft_v6 {
                self.receiver_v6 = ipv6;
            } else if self.endpoints.iter().any(|endpoint| endpoint.advertising) {
                return;
            }
            if self.receiver_v6 {
                Ok(forge_interfaces(&forge))
            } else {
                interfaces(&self.memberships())
            }
        };
        #[cfg(not(windows))]
        let candidates = interfaces();
        let candidates = match candidates {
            Ok(candidates) => {
                if self.interface_error.take().is_some() {
                    logging!("LAN", @DEBUG "Session {session}: multicast interface lookup recovered");
                }
                candidates
            }
            Err(error) => {
                let detail = socket_error(&error);
                if self.interface_error.replace(detail) != Some(detail) {
                    logging!("LAN", @WARN "Session {session}: multicast interface lookup failed: {error}");
                }
                vec![Interface {
                    index: 0,
                    ip: Ipv4Addr::LOCALHOST.into(),
                }]
            }
        };
        self.select(candidates);
    }

    fn select(&mut self, candidates: Vec<Interface>) {
        let session = self.session;
        self.pause();
        self.bind_errors.retain(|interface, _| candidates.contains(interface));
        for interface in candidates {
            let endpoint = match self.endpoints.iter_mut().find(|endpoint| endpoint.interface.ip == interface.ip) {
                Some(endpoint) => {
                    if endpoint.interface != interface {
                        endpoint.interface = interface;
                        endpoint.multicast_configured = false;
                    }
                    endpoint
                }
                None => {
                    // Keep previously advertised listeners alive until room teardown
                    if self.endpoints.len() >= MAX_INTERFACE_LISTENERS
                        && interface.ip != self.primary.ip()
                    {
                        continue;
                    }
                    match Endpoint::bind(interface, self.primary, session) {
                        Ok(endpoint) => {
                            self.bind_errors.remove(&interface);
                            self.endpoints.push(endpoint);
                            self.endpoints.last_mut().unwrap()
                        }
                        Err(error) => {
                            let detail = socket_error(&error);
                            if self.bind_errors.insert(interface, detail) != Some(detail) {
                                let address = SocketAddr::new(interface.ip, self.primary.port());
                                logging!("LAN", @WARN "Session {session}: cannot bind LAN endpoint {}: {:?}, socket error {:?}", endpoint_label(address), detail.0, detail.1);
                            }
                            continue;
                        }
                    }
                }
            };
            endpoint.advertising = true;
            endpoint.configure_multicast(session);
            if cfg!(windows) {
                break;
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn send_fixture(&mut self, source: IpAddr, receiver: SocketAddr) -> io::Result<()> {
        self.select(vec![Interface { index: 0, ip: source }]);
        let endpoint = self.endpoints.iter().find(|endpoint| endpoint.advertising && endpoint.bound.ip() == source)
            .ok_or(io::ErrorKind::AddrNotAvailable)?;
        endpoint.sender.send_to(endpoint.packet.as_bytes(), receiver)?;
        Ok(())
    }

    pub(crate) fn poll_accept(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<(TcpStream, SocketAddr, IpAddr)> {
        let mut index = 0;
        while let Some(endpoint) = self.endpoints.get(index) {
            let Some(listener) = &endpoint.listener else {
                index += 1;
                continue;
            };
            match listener.poll_accept(cx) {
                Poll::Ready(Ok((stream, peer))) => {
                    return Poll::Ready((stream, peer, endpoint.interface.ip));
                }
                Poll::Ready(Err(error)) => {
                    let removed = self.endpoints.remove(index);
                    logging!("LAN", @WARN "Session {}: TCP proxy accept failed at {}: {:?}, socket error {:?}", self.session, endpoint_label(removed.bound), error.kind(), error.raw_os_error());
                }
                Poll::Pending => index += 1,
            }
        }
        Poll::Pending
    }
}

impl Drop for Advertisements {
    fn drop(&mut self) {
        logging!("LAN", @DEBUG "Session {}: advertisement worker stopped after {} sends accepted by OS", self.session, self.sent);
    }
}
