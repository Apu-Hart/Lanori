//! Multi-NIC egress manager
//!
//! Policies:
//! - `Auto` (default): respect active VPN, proxy, or corporate routes; with multiple physical NICs and no VPN,
//!   score by link state, default route, IPv4/IPv6, probed gateway health, RTT/jitter/loss, and switch hysteresis
//! - `FollowSystem`: defer entirely to the OS routing table
//! - `SpecificInterface(name)`: bind strictly to the named adapter, fail explicitly if missing, down, or without a usable IP

use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", content = "interface", rename_all = "snake_case")]
pub enum EgressPolicy {
    #[default]
    Auto,
    FollowSystem,
    SpecificInterface(String),
}

impl EgressPolicy {
    pub fn display_label(&self) -> String {
        match self {
            Self::Auto => "自动".into(),
            Self::FollowSystem => "跟随系统".into(),
            Self::SpecificInterface(name) => name.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterfaceKind {
    Ethernet,
    Wifi,
    VpnOrTunnel,
    VirtualOrBridge,
    Loopback,
    Unknown,
}

/// Separate static gateway configuration from probed reachability and link quality
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InterfaceQuality {
    pub gateway_probed: bool,
    pub gateway_reachable: bool,
    pub rtt_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub loss_pct: Option<f64>,
    pub public_reachable: Option<bool>,
    pub peer_reachable: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NetworkAdapterInfo {
    /// OS adapter name for EasyTier and socket binding
    pub name: String,
    /// User-facing adapter name (for example, Ethernet or WLAN)
    pub friendly_name: String,
    pub index: u32,
    pub kind: InterfaceKind,
    pub is_up: bool,
    pub has_default_route: bool,
    pub ipv4s: Vec<Ipv4Addr>,
    pub ipv6s: Vec<Ipv6Addr>,
    pub gateway_ipv4: Option<Ipv4Addr>,
    pub metric: u32,
    pub quality: InterfaceQuality,
}

impl NetworkAdapterInfo {
    pub fn primary_ipv4(&self) -> Option<Ipv4Addr> {
        self.ipv4s
            .iter()
            .copied()
            .find(|ip| !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EgressSelection {
    pub policy: EgressPolicy,
    pub active_interface: Option<String>,
    pub active_friendly_name: String,
    /// Binding value for `ET_TERRALINK_BIND_INTERFACE` or runtime egress RPC, `None` follows the OS route table
    pub bind_interface_arg: Option<String>,
    pub vpn_active: bool,
    pub score: i32,
    pub reason: String,
}

#[derive(Clone, Debug)]
pub struct SwitchHysteresis {
    pub last_switch_at: Instant,
    pub min_cooldown: Duration,
    pub min_score_margin: i32,
}

impl Default for SwitchHysteresis {
    fn default() -> Self {
        Self {
            last_switch_at: Instant::now() - Duration::from_secs(60),
            min_cooldown: Duration::from_secs(15),
            min_score_margin: 15,
        }
    }
}

pub fn classify_interface_name(name: &str, friendly: &str, if_type: u32) -> InterfaceKind {
    let lower = format!("{name} {friendly}").to_ascii_lowercase();
    if if_type == 24 || lower.contains("loopback") || lower == "lo" {
        return InterfaceKind::Loopback;
    }
    const VPN_MARKERS: &[&str] = &[
        "wintun", "wireguard", "wg", "tailscale", "zerotier", "clash", "mihomo",
        "sing-box", "singbox", "openvpn", "tap-windows", "tun", "utun", "ppp",
        "vpn", "fortinet", "cisco", "anyconnect", "easytier", "nekoray", "v2ray",
    ];
    if if_type == 131 || VPN_MARKERS.iter().any(|m| lower.contains(m)) {
        return InterfaceKind::VpnOrTunnel;
    }
    const VIRTUAL_MARKERS: &[&str] = &[
        "hyper-v", "vethernet", "vmware", "virtualbox", "vbox", "docker",
        "wsl", "bridge", "bluetooth", "npcap", "teredo", "isatap",
    ];
    if if_type == 53 || VIRTUAL_MARKERS.iter().any(|m| lower.contains(m)) {
        return InterfaceKind::VirtualOrBridge;
    }
    if if_type == 71
        || lower.contains("wi-fi")
        || lower.contains("wifi")
        || lower.contains("wlan")
        || lower.contains("wireless")
    {
        return InterfaceKind::Wifi;
    }
    if if_type == 6
        || lower.contains("ethernet")
        || lower.contains("以太网")
        || lower.starts_with("en")
        || lower.starts_with("eth")
    {
        return InterfaceKind::Ethernet;
    }
    InterfaceKind::Unknown
}

pub fn score_adapter(adapter: &NetworkAdapterInfo) -> i32 {
    if !adapter.is_up || adapter.kind == InterfaceKind::Loopback {
        return -10_000;
    }
    let has_usable_v4 = adapter.primary_ipv4().is_some();
    let has_global_v6 = adapter.ipv6s.iter().any(|ip| {
        !ip.is_loopback() && !ip.is_unspecified() && (ip.segments()[0] & 0xe000) == 0x2000
    });
    if !has_usable_v4 && !has_global_v6 {
        return -5_000;
    }

    let mut score = 0i32;
    score += match adapter.kind {
        InterfaceKind::Ethernet => 100,
        InterfaceKind::Wifi => 75,
        InterfaceKind::Unknown => 50,
        InterfaceKind::VpnOrTunnel => 40,
        InterfaceKind::VirtualOrBridge => -200,
        InterfaceKind::Loopback => -10_000,
    };
    if adapter.has_default_route {
        score += 40;
    }
    if adapter.gateway_ipv4.is_some() {
        score += 10;
    }
    if has_usable_v4 {
        score += 15;
    }
    if has_global_v6 {
        score += 10;
    }

    // Score reachability only after an actual gateway probe
    if adapter.quality.gateway_probed {
        if adapter.quality.gateway_reachable {
            score += 25;
        } else {
            score -= 80;
        }
    }
    if let Some(rtt) = adapter.quality.rtt_ms {
        score -= (rtt.clamp(0.0, 200.0) / 5.0) as i32;
    }
    if let Some(jitter) = adapter.quality.jitter_ms {
        score -= (jitter.clamp(0.0, 100.0) / 4.0) as i32;
    }
    if let Some(loss) = adapter.quality.loss_pct {
        score -= (loss.clamp(0.0, 25.0) * 4.0) as i32;
    }
    if adapter.quality.public_reachable == Some(true) {
        score += 10;
    }
    if adapter.quality.peer_reachable == Some(true) {
        score += 15;
    }
    score += (10i32).saturating_sub((adapter.metric / 50) as i32).max(0);
    score
}

pub fn select_egress(
    policy: &EgressPolicy,
    adapters: &[NetworkAdapterInfo],
    current_iface: Option<&str>,
    hysteresis: Option<&SwitchHysteresis>,
) -> Result<EgressSelection, String> {
    let vpn_active = adapters.iter().any(|a| {
        a.is_up
            && a.kind == InterfaceKind::VpnOrTunnel
            && (a.has_default_route || a.gateway_ipv4.is_some())
            && !a.ipv4s.is_empty()
    });

    match policy {
        EgressPolicy::FollowSystem => Ok(EgressSelection {
            policy: policy.clone(),
            active_interface: None,
            active_friendly_name: "跟随系统".into(),
            bind_interface_arg: None,
            vpn_active,
            score: 0,
            reason: "已按设置完全遵循操作系统默认路由".into(),
        }),
        EgressPolicy::SpecificInterface(target) => {
            let trimmed = target.trim();
            if trimmed.is_empty() {
                return Err("未指定具体网卡名称".into());
            }
            let Some(found) = adapters.iter().find(|a| {
                a.name.eq_ignore_ascii_case(trimmed)
                    || a.friendly_name.eq_ignore_ascii_case(trimmed)
            }) else {
                return Err(format!("指定出口网卡不存在: {trimmed}"));
            };
            if !found.is_up {
                return Err(format!("指定出口网卡未连接: {}", found.friendly_name));
            }
            let has_ip = found.primary_ipv4().is_some()
                || found
                    .ipv6s
                    .iter()
                    .any(|ip| !ip.is_loopback() && !ip.is_unspecified());
            if !has_ip {
                return Err(format!("指定出口网卡无可用 IP 地址: {}", found.friendly_name));
            }
            Ok(EgressSelection {
                policy: policy.clone(),
                active_interface: Some(found.name.clone()),
                active_friendly_name: found.friendly_name.clone(),
                bind_interface_arg: Some(found.name.clone()),
                vpn_active,
                score: score_adapter(found),
                reason: format!("已显式绑定网卡 {}", found.friendly_name),
            })
        }
        EgressPolicy::Auto => {
            if vpn_active {
                return Ok(EgressSelection {
                    policy: EgressPolicy::Auto,
                    active_interface: None,
                    active_friendly_name: "自动（遵循系统 VPN/代理）".into(),
                    bind_interface_arg: None,
                    vpn_active: true,
                    score: 0,
                    reason: "检测到活动 VPN 或虚拟代理路由，尊重系统路由策略不强行绕过".into(),
                });
            }

            let up_physical_count = adapters
                .iter()
                .filter(|a| {
                    a.is_up
                        && matches!(
                            a.kind,
                            InterfaceKind::Ethernet | InterfaceKind::Wifi | InterfaceKind::Unknown
                        )
                        && (a.primary_ipv4().is_some()
                            || a.ipv6s
                                .iter()
                                .any(|ip| !ip.is_loopback() && !ip.is_unspecified()))
                })
                .count();

            let mut physical: Vec<(&NetworkAdapterInfo, i32)> = adapters
                .iter()
                .filter(|a| {
                    a.is_up
                        && matches!(
                            a.kind,
                            InterfaceKind::Ethernet | InterfaceKind::Wifi | InterfaceKind::Unknown
                        )
                })
                .map(|a| (a, score_adapter(a)))
                .filter(|(_, s)| *s > 0)
                .collect();

            physical.sort_by(|a, b| b.1.cmp(&a.1));

            let Some((best, best_score)) = physical.first().copied() else {
                return Ok(EgressSelection {
                    policy: EgressPolicy::Auto,
                    active_interface: None,
                    active_friendly_name: "自动（系统默认）".into(),
                    bind_interface_arg: None,
                    vpn_active: false,
                    score: 0,
                    reason: "未检测到多物理网卡差异，使用系统默认出口".into(),
                });
            };

            if let Some(cur_name) = current_iface {
                if let Some((cur, cur_score)) =
                    physical.iter().copied().find(|(a, _)| a.name == cur_name)
                {
                    let h = hysteresis.cloned().unwrap_or_default();
                    let in_cooldown = h.last_switch_at.elapsed() < h.min_cooldown;
                    let small_gain = best_score.saturating_sub(cur_score) < h.min_score_margin;
                    let cur_gateway_dead =
                        cur.quality.gateway_probed && !cur.quality.gateway_reachable;
                    if best.name != cur.name && !cur_gateway_dead && (in_cooldown || small_gain) {
                        let bind = if up_physical_count > 1 {
                            Some(cur.name.clone())
                        } else {
                            None
                        };
                        return Ok(EgressSelection {
                            policy: EgressPolicy::Auto,
                            active_interface: Some(cur.name.clone()),
                            active_friendly_name: cur.friendly_name.clone(),
                            bind_interface_arg: bind,
                            vpn_active: false,
                            score: cur_score,
                            reason: format!(
                                "保持当前稳定出口 {}（防抖滞后避免频繁切换）",
                                cur.friendly_name
                            ),
                        });
                    }
                }
            }

            // Pin the bound interface when multiple physical NICs are up so failover overrides OS metrics
            let bind_arg = if up_physical_count > 1 {
                Some(best.name.clone())
            } else {
                None
            };
            Ok(EgressSelection {
                policy: EgressPolicy::Auto,
                active_interface: Some(best.name.clone()),
                active_friendly_name: best.friendly_name.clone(),
                bind_interface_arg: bind_arg,
                vpn_active: false,
                score: best_score,
                reason: if up_physical_count > 1 {
                    format!("多网卡优选 {}（评分 {}）", best.friendly_name, best_score)
                } else {
                    format!("单物理出口 {}（跟随系统路由）", best.friendly_name)
                },
            })
        }
    }
}

/// Resolve primary IPv4 `(local_ip, gateway_ip)` under the active egress policy without silently borrowing another NIC
pub fn discover_primary_gateway(
    adapters: &[NetworkAdapterInfo],
    policy: &EgressPolicy,
) -> Option<(Ipv4Addr, Ipv4Addr)> {
    discover_primary_gateway_with_os_hint(adapters, policy, query_os_best_ipv4_interface_index())
}

pub fn discover_primary_gateway_with_os_hint(
    adapters: &[NetworkAdapterInfo],
    policy: &EgressPolicy,
    os_best_if_index: Option<u32>,
) -> Option<(Ipv4Addr, Ipv4Addr)> {
    match policy {
        EgressPolicy::SpecificInterface(_) => {
            let selected = select_egress(policy, adapters, None, None).ok()?;
            let name = selected.active_interface?;
            let ad = adapters.iter().find(|a| a.name == name)?;
            Some((ad.primary_ipv4()?, ad.gateway_ipv4?))
        }
        EgressPolicy::FollowSystem => {
            if let Some(idx) = os_best_if_index {
                let ad = adapters.iter().find(|a| a.index == idx && a.is_up)?;
                if matches!(
                    ad.kind,
                    InterfaceKind::Loopback
                        | InterfaceKind::VirtualOrBridge
                        | InterfaceKind::VpnOrTunnel
                ) {
                    return None;
                }
                return Some((ad.primary_ipv4()?, ad.gateway_ipv4?));
            }
            // Fallback when OS route API is unavailable: pick the lowest-metric online physical default route
            adapters
                .iter()
                .filter(|ad| {
                    ad.is_up
                        && ad.has_default_route
                        && !matches!(
                            ad.kind,
                            InterfaceKind::Loopback
                                | InterfaceKind::VirtualOrBridge
                                | InterfaceKind::VpnOrTunnel
                        )
                        && ad.gateway_ipv4.is_some()
                        && ad.primary_ipv4().is_some()
                })
                .min_by_key(|ad| ad.metric)
                .and_then(|ad| Some((ad.primary_ipv4()?, ad.gateway_ipv4?)))
        }
        EgressPolicy::Auto => {
            let selected = select_egress(policy, adapters, None, None).ok()?;
            if selected.vpn_active {
                // Respect active VPN routes, never bypass them to touch LAN router mappings
                return None;
            }
            let name = selected.active_interface?;
            let ad = adapters.iter().find(|a| a.name == name)?;
            Some((ad.primary_ipv4()?, ad.gateway_ipv4?))
        }
    }
}

/// Probe local gateways on up to 4 candidate online physical NICs with bounded, low-frequency checks
pub fn probe_adapters_quality(adapters: &mut [NetworkAdapterInfo]) {
    let mut probed_count = 0usize;
    for ad in adapters.iter_mut() {
        if probed_count >= 4 {
            break;
        }
        if !ad.is_up
            || !matches!(
                ad.kind,
                InterfaceKind::Ethernet | InterfaceKind::Wifi | InterfaceKind::Unknown
            )
        {
            continue;
        }
        let (Some(local_ip), Some(gw_ip)) = (ad.primary_ipv4(), ad.gateway_ipv4) else {
            continue;
        };
        probed_count += 1;
        ad.quality = probe_gateway_quality(local_ip, gw_ip, 3, Duration::from_millis(300));
    }
}

/// Bind strictly to `local_ip` when probing gateway RTT, jitter, and loss to avoid cross-NIC leakage
pub fn probe_gateway_quality(
    local_ip: Ipv4Addr,
    gateway: Ipv4Addr,
    probes: usize,
    timeout: Duration,
) -> InterfaceQuality {
    let probes = probes.clamp(1, 4);
    #[cfg(target_os = "windows")]
    if let Some(q) = win_enum::probe_gateway_icmp_bound(local_ip, gateway, probes, timeout) {
        if q.gateway_reachable {
            return q;
        }
    }

    // Fallback probe: connect to common gateway ports from `local_ip`, connect or RST both confirm L3 reachability
    probe_gateway_tcp_bound(local_ip, gateway, &[53, 80], probes, timeout)
}

pub fn probe_gateway_tcp_bound(
    local_ip: Ipv4Addr,
    gateway: Ipv4Addr,
    ports: &[u16],
    probes: usize,
    timeout: Duration,
) -> InterfaceQuality {
    let probes = probes.clamp(1, 4);
    let mut rtts = Vec::with_capacity(probes);
    let mut sent = 0usize;

    for i in 0..probes {
        let port = ports[i % ports.len()];
        sent += 1;
        if let Some(rtt_ms) = single_bound_tcp_probe(local_ip, gateway, port, timeout) {
            rtts.push(rtt_ms);
        }
        if i + 1 < probes {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    summarize_probe_samples(sent, &rtts)
}

fn single_bound_tcp_probe(
    local_ip: Ipv4Addr,
    gateway: Ipv4Addr,
    port: u16,
    timeout: Duration,
) -> Option<f64> {
    let sock = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )
    .ok()?;
    let bind_addr = SocketAddr::V4(SocketAddrV4::new(local_ip, 0));
    sock.bind(&bind_addr.into()).ok()?;
    let target = SocketAddr::V4(SocketAddrV4::new(gateway, port));
    let started = Instant::now();
    match sock.connect_timeout(&target.into(), timeout) {
        Ok(()) => Some(started.elapsed().as_secs_f64() * 1000.0),
        Err(err) if err.kind() == ErrorKind::ConnectionRefused => {
            // Active TCP RST from the gateway confirms L3 connectivity
            Some(started.elapsed().as_secs_f64() * 1000.0)
        }
        Err(_) => None,
    }
}

fn summarize_probe_samples(sent: usize, rtts: &[f64]) -> InterfaceQuality {
    if sent == 0 {
        return InterfaceQuality::default();
    }
    if rtts.is_empty() {
        return InterfaceQuality {
            gateway_probed: true,
            gateway_reachable: false,
            rtt_ms: None,
            jitter_ms: None,
            loss_pct: Some(100.0),
            public_reachable: None,
            peer_reachable: None,
        };
    }
    let mean = rtts.iter().sum::<f64>() / rtts.len() as f64;
    let jitter = if rtts.len() >= 2 {
        let diffs: f64 = rtts.windows(2).map(|w| (w[1] - w[0]).abs()).sum();
        diffs / (rtts.len() - 1) as f64
    } else {
        0.0
    };
    let lost = sent.saturating_sub(rtts.len());
    let loss_pct = (lost as f64 / sent as f64) * 100.0;
    InterfaceQuality {
        gateway_probed: true,
        gateway_reachable: true,
        rtt_ms: Some((mean * 100.0).round() / 100.0),
        jitter_ms: Some((jitter * 100.0).round() / 100.0),
        loss_pct: Some((loss_pct * 10.0).round() / 10.0),
        public_reachable: None,
        peer_reachable: None,
    }
}

#[cfg(target_os = "windows")]
pub fn query_os_best_ipv4_interface_index() -> Option<u32> {
    win_enum::query_best_interface_index(Ipv4Addr::new(1, 1, 1, 1))
}

#[cfg(not(target_os = "windows"))]
pub fn query_os_best_ipv4_interface_index() -> Option<u32> {
    None
}

#[cfg(target_os = "windows")]
pub fn enumerate_adapters() -> Vec<NetworkAdapterInfo> {
    win_enum::enumerate_windows_adapters(false, false).unwrap_or_default()
}

#[cfg(windows)]
pub(crate) fn multicast_adapters() -> std::io::Result<Vec<NetworkAdapterInfo>> {
    win_enum::enumerate_windows_adapters(true, false)
}

#[cfg(windows)]
pub(crate) fn multicast_adapters_v6() -> std::io::Result<Vec<NetworkAdapterInfo>> {
    win_enum::enumerate_windows_adapters(true, true)
}

#[cfg(not(target_os = "windows"))]
pub fn enumerate_adapters() -> Vec<NetworkAdapterInfo> {
    let mut by_name: std::collections::BTreeMap<String, NetworkAdapterInfo> =
        std::collections::BTreeMap::new();
    if let Ok(list) = local_ip_address::list_afinet_netifas() {
        for (idx, (name, ip)) in list.into_iter().enumerate() {
            let entry = by_name.entry(name.clone()).or_insert_with(|| {
                let kind = classify_interface_name(&name, &name, 0);
                NetworkAdapterInfo {
                    name: name.clone(),
                    friendly_name: name.clone(),
                    index: (idx + 1) as u32,
                    kind,
                    is_up: true,
                    has_default_route: kind != InterfaceKind::Loopback,
                    ipv4s: Vec::new(),
                    ipv6s: Vec::new(),
                    gateway_ipv4: None,
                    metric: 100,
                    quality: InterfaceQuality::default(),
                }
            });
            match ip {
                IpAddr::V4(v4) => entry.ipv4s.push(v4),
                IpAddr::V6(v6) => entry.ipv6s.push(v6),
            }
        }
    }
    by_name.into_values().collect()
}

#[cfg(target_os = "windows")]
mod win_enum {
    use super::*;
    use std::ffi::{CStr, c_void};
    use std::ptr::{null, null_mut};

    const AF_UNSPEC: u32 = 0;
    const AF_INET: u16 = 2;
    const AF_INET6: u16 = 23;
    const GAA_FLAG_INCLUDE_GATEWAYS: u32 = 0x0080;
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    const ERROR_SUCCESS: u32 = 0;
    const IF_OPER_STATUS_UP: u32 = 1;
    const IP_ADAPTER_NO_MULTICAST: u32 = 0x10;
    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;
    const IP_SUCCESS: u32 = 0;

    #[repr(C)]
    struct SocketAddress {
        lp_sockaddr: *const u8,
        i_sockaddr_length: i32,
    }

    #[repr(C)]
    struct SockAddrIn {
        sin_family: u16,
        sin_port: u16,
        sin_addr: [u8; 4],
        sin_zero: [u8; 8],
    }

    #[repr(C)]
    struct IpAdapterUnicastAddressLh {
        length: u32,
        flags: u32,
        next: *const IpAdapterUnicastAddressLh,
        address: SocketAddress,
    }

    #[repr(C)]
    struct IpAdapterGatewayAddressLh {
        length: u32,
        reserved: u32,
        next: *const IpAdapterGatewayAddressLh,
        address: SocketAddress,
    }

    #[repr(C)]
    struct IpAdapterAddressesLh {
        length: u32,
        if_index: u32,
        next: *const IpAdapterAddressesLh,
        adapter_name: *const i8,
        first_unicast_address: *const IpAdapterUnicastAddressLh,
        first_anycast_address: *const c_void,
        first_multicast_address: *const c_void,
        first_dns_server_address: *const c_void,
        dns_suffix: *const u16,
        description: *const u16,
        friendly_name: *const u16,
        physical_address: [u8; 8],
        physical_address_length: u32,
        flags: u32,
        mtu: u32,
        if_type: u32,
        oper_status: u32,
        ipv6_if_index: u32,
        zone_indices: [u32; 16],
        first_prefix: *const c_void,
        transmit_link_speed: u64,
        receive_link_speed: u64,
        first_wins_server_address: *const c_void,
        first_gateway_address: *const IpAdapterGatewayAddressLh,
        ipv4_metric: u32,
        ipv6_metric: u32,
    }

    #[repr(C)]
    struct IcmpEchoReplyHeader {
        address: u32,
        status: u32,
        round_trip_time: u32,
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetAdaptersAddresses(
            family: u32,
            flags: u32,
            reserved: *mut c_void,
            adapter_addresses: *mut c_void,
            size_pointer: *mut u32,
        ) -> u32;
        fn GetBestInterfaceEx(dest_addr: *const c_void, best_if_index: *mut u32) -> u32;
        fn IcmpCreateFile() -> *mut c_void;
        fn IcmpCloseHandle(icmp_handle: *mut c_void) -> i32;
        fn IcmpSendEcho2Ex(
            icmp_handle: *mut c_void,
            event: *mut c_void,
            apc_routine: *const c_void,
            apc_context: *const c_void,
            source_address: u32,
            destination_address: u32,
            request_data: *const u8,
            request_size: u16,
            request_options: *const c_void,
            reply_buffer: *mut c_void,
            reply_size: u32,
            timeout: u32,
        ) -> u32;
    }

    pub(super) fn query_best_interface_index(dest: Ipv4Addr) -> Option<u32> {
        let sa = SockAddrIn {
            sin_family: AF_INET,
            sin_port: 80u16.to_be(),
            sin_addr: dest.octets(),
            sin_zero: [0; 8],
        };
        let mut best_idx: u32 = 0;
        let rc = unsafe { GetBestInterfaceEx(&sa as *const SockAddrIn as *const c_void, &mut best_idx) };
        if rc == ERROR_SUCCESS && best_idx != 0 {
            Some(best_idx)
        } else {
            None
        }
    }

    pub(super) fn probe_gateway_icmp_bound(
        local_ip: Ipv4Addr,
        gateway: Ipv4Addr,
        probes: usize,
        timeout: Duration,
    ) -> Option<InterfaceQuality> {
        let handle = unsafe { IcmpCreateFile() };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let src_u32 = u32::from_ne_bytes(local_ip.octets());
        let dst_u32 = u32::from_ne_bytes(gateway.octets());
        let payload = *b"TerraLinkProbe!!";
        let mut reply_buf = [0u8; 256];
        let timeout_ms = timeout.as_millis().clamp(50, 1500) as u32;
        let mut rtts = Vec::with_capacity(probes);

        for i in 0..probes {
            reply_buf.fill(0);
            let started = Instant::now();
            let count = unsafe {
                IcmpSendEcho2Ex(
                    handle,
                    null_mut(),
                    null(),
                    null(),
                    src_u32,
                    dst_u32,
                    payload.as_ptr(),
                    payload.len() as u16,
                    null(),
                    reply_buf.as_mut_ptr() as *mut c_void,
                    reply_buf.len() as u32,
                    timeout_ms,
                )
            };
            if count > 0 {
                let hdr = unsafe { &*(reply_buf.as_ptr() as *const IcmpEchoReplyHeader) };
                if hdr.status == IP_SUCCESS {
                    let measured = started.elapsed().as_secs_f64() * 1000.0;
                    let rtt = if hdr.round_trip_time > 0 {
                        (hdr.round_trip_time as f64).min(measured.max(1.0))
                    } else {
                        measured
                    };
                    rtts.push(rtt);
                }
            }
            if i + 1 < probes {
                std::thread::sleep(Duration::from_millis(12));
            }
        }
        unsafe {
            let _ = IcmpCloseHandle(handle);
        }
        Some(summarize_probe_samples(probes, &rtts))
    }

    unsafe fn wide_to_string(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while len < 512 && unsafe { *ptr.add(len) } != 0 {
            len += 1;
        }
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr, len) })
    }

    unsafe fn parse_sockaddr(sa: &SocketAddress) -> Option<IpAddr> {
        if sa.lp_sockaddr.is_null() || sa.i_sockaddr_length < 4 {
            return None;
        }
        let family = u16::from_ne_bytes([
            unsafe { *sa.lp_sockaddr },
            unsafe { *sa.lp_sockaddr.add(1) },
        ]);
        if family == AF_INET && sa.i_sockaddr_length >= 8 {
            let b = unsafe { std::slice::from_raw_parts(sa.lp_sockaddr.add(4), 4) };
            Some(IpAddr::V4(Ipv4Addr::new(b[0], b[1], b[2], b[3])))
        } else if family == AF_INET6 && sa.i_sockaddr_length >= 24 {
            let mut b = [0u8; 16];
            b.copy_from_slice(unsafe { std::slice::from_raw_parts(sa.lp_sockaddr.add(8), 16) });
            Some(IpAddr::V6(Ipv6Addr::from(b)))
        } else {
            None
        }
    }

    pub(super) fn enumerate_windows_adapters(
        multicast_only: bool,
        ipv6_index: bool,
    ) -> std::io::Result<Vec<NetworkAdapterInfo>> {
        let mut buf_len: u32 = 32 * 1024;
        let mut buf: Vec<u8> = vec![0u8; buf_len as usize];
        let mut rc = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC,
                GAA_FLAG_INCLUDE_GATEWAYS,
                null_mut(),
                buf.as_mut_ptr() as *mut c_void,
                &mut buf_len,
            )
        };
        if rc == ERROR_BUFFER_OVERFLOW && buf_len <= 4 * 1024 * 1024 {
            buf.resize(buf_len as usize, 0);
            rc = unsafe {
                GetAdaptersAddresses(
                    AF_UNSPEC,
                    GAA_FLAG_INCLUDE_GATEWAYS,
                    null_mut(),
                    buf.as_mut_ptr() as *mut c_void,
                    &mut buf_len,
                )
            };
        }
        if rc != ERROR_SUCCESS {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }

        let mut out = Vec::new();
        let mut cur = buf.as_ptr() as *const IpAdapterAddressesLh;
        let mut guard_count = 0usize;
        while !cur.is_null() && guard_count < 256 {
            guard_count += 1;
            let row = unsafe { &*cur };
            cur = row.next;
            if multicast_only
                && (row.oper_status != IF_OPER_STATUS_UP || row.flags & IP_ADAPTER_NO_MULTICAST != 0)
            {
                continue;
            }
            let name = if row.adapter_name.is_null() {
                String::new()
            } else {
                unsafe { CStr::from_ptr(row.adapter_name) }
                    .to_string_lossy()
                    .into_owned()
            };
            let friendly = unsafe { wide_to_string(row.friendly_name) };
            let desc = unsafe { wide_to_string(row.description) };
            let kind = classify_interface_name(&format!("{name} {desc}"), &friendly, row.if_type);

            let mut ipv4s = Vec::new();
            let mut ipv6s = Vec::new();
            let mut u = row.first_unicast_address;
            let mut u_guard = 0usize;
            while !u.is_null() && u_guard < 64 {
                u_guard += 1;
                if let Some(ip) = unsafe { parse_sockaddr(&(*u).address) } {
                    match ip {
                        IpAddr::V4(v4) => ipv4s.push(v4),
                        IpAddr::V6(v6) => ipv6s.push(v6),
                    }
                }
                u = unsafe { (*u).next };
            }

            let mut gateway_ipv4 = None;
            let mut g = row.first_gateway_address;
            let mut g_guard = 0usize;
            while !g.is_null() && g_guard < 16 {
                g_guard += 1;
                if let Some(IpAddr::V4(gw)) = unsafe { parse_sockaddr(&(*g).address) } {
                    if !gw.is_unspecified() && !gw.is_loopback() {
                        gateway_ipv4 = Some(gw);
                        break;
                    }
                }
                g = unsafe { (*g).next };
            }

            // Do not treat a configured gateway as reachable before `probe_adapters_quality` runs
            out.push(NetworkAdapterInfo {
                name: if friendly.is_empty() {
                    name.clone()
                } else {
                    friendly.clone()
                },
                friendly_name: if friendly.is_empty() { name } else { friendly },
                index: if ipv6_index { row.ipv6_if_index } else { row.if_index },
                kind,
                is_up: row.oper_status == IF_OPER_STATUS_UP,
                has_default_route: gateway_ipv4.is_some(),
                ipv4s,
                ipv6s,
                gateway_ipv4,
                metric: if ipv6_index { row.ipv6_metric } else { row.ipv4_metric },
                quality: InterfaceQuality::default(),
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_adapter(
        name: &str,
        index: u32,
        kind: InterfaceKind,
        up: bool,
        ip: Option<Ipv4Addr>,
        gw: Option<Ipv4Addr>,
        metric: u32,
    ) -> NetworkAdapterInfo {
        NetworkAdapterInfo {
            name: name.into(),
            friendly_name: name.into(),
            index,
            kind,
            is_up: up,
            has_default_route: gw.is_some(),
            ipv4s: ip.into_iter().collect(),
            ipv6s: Vec::new(),
            gateway_ipv4: gw,
            metric,
            quality: InterfaceQuality::default(),
        }
    }

    #[test]
    fn auto_respects_active_vpn_and_reacts_to_vpn_route_changes() {
        let eth = mk_adapter(
            "Ethernet",
            10,
            InterfaceKind::Ethernet,
            true,
            Some(Ipv4Addr::new(192, 168, 1, 10)),
            Some(Ipv4Addr::new(192, 168, 1, 1)),
            15,
        );
        let wifi = mk_adapter(
            "WLAN",
            11,
            InterfaceKind::Wifi,
            true,
            Some(Ipv4Addr::new(192, 168, 1, 20)),
            Some(Ipv4Addr::new(192, 168, 1, 1)),
            25,
        );
        let vpn = mk_adapter(
            "Mihomo-TUN",
            12,
            InterfaceKind::VpnOrTunnel,
            true,
            Some(Ipv4Addr::new(198, 18, 0, 1)),
            Some(Ipv4Addr::new(198, 18, 0, 2)),
            5,
        );

        // Prefer wired Ethernet when multiple NICs are up without VPN
        let before = select_egress(&EgressPolicy::Auto, &[wifi.clone(), eth.clone()], None, None).unwrap();
        assert!(!before.vpn_active);
        assert_eq!(before.bind_interface_arg.as_deref(), Some("Ethernet"));

        // Yield immediately to system VPN routes when VPN becomes active
        let during_vpn =
            select_egress(&EgressPolicy::Auto, &[wifi.clone(), eth.clone(), vpn], Some("Ethernet"), None).unwrap();
        assert!(during_vpn.vpn_active);
        assert_eq!(during_vpn.bind_interface_arg, None);

        // Return to physical multi-NIC selection after VPN disconnects
        let after_vpn = select_egress(&EgressPolicy::Auto, &[wifi, eth], None, None).unwrap();
        assert!(!after_vpn.vpn_active);
        assert_eq!(after_vpn.bind_interface_arg.as_deref(), Some("Ethernet"));
    }

    #[test]
    fn auto_prefers_wired_over_wifi_and_hysteresis_prevents_flapping() {
        let mut wifi = mk_adapter(
            "WLAN",
            2,
            InterfaceKind::Wifi,
            true,
            Some(Ipv4Addr::new(192, 168, 1, 20)),
            Some(Ipv4Addr::new(192, 168, 1, 1)),
            25,
        );
        let mut eth = mk_adapter(
            "以太网",
            1,
            InterfaceKind::Ethernet,
            true,
            Some(Ipv4Addr::new(192, 168, 1, 10)),
            Some(Ipv4Addr::new(192, 168, 1, 1)),
            10,
        );
        let sel = select_egress(&EgressPolicy::Auto, &[wifi.clone(), eth.clone()], None, None).unwrap();
        assert_eq!(sel.bind_interface_arg.as_deref(), Some("以太网"));

        // Stay on healthy WLAN during cooldown to avoid route flapping
        wifi.quality = InterfaceQuality {
            gateway_probed: true,
            gateway_reachable: true,
            rtt_ms: Some(4.0),
            jitter_ms: Some(0.5),
            loss_pct: Some(0.0),
            ..Default::default()
        };
        let recent = SwitchHysteresis {
            last_switch_at: Instant::now(),
            min_cooldown: Duration::from_secs(15),
            min_score_margin: 15,
        };
        let held =
            select_egress(&EgressPolicy::Auto, &[wifi.clone(), eth.clone()], Some("WLAN"), Some(&recent))
                .unwrap();
        assert_eq!(held.bind_interface_arg.as_deref(), Some("WLAN"));

        // Pick reachable Wi-Fi when Ethernet gateway fails probe, ignore static Ethernet config
        eth.quality = InterfaceQuality {
            gateway_probed: true,
            gateway_reachable: false,
            loss_pct: Some(100.0),
            ..Default::default()
        };
        let failover = select_egress(&EgressPolicy::Auto, &[wifi, eth], Some("以太网"), Some(&recent)).unwrap();
        assert_eq!(failover.bind_interface_arg.as_deref(), Some("WLAN"));
    }

    #[test]
    fn specific_interface_and_follow_system_gateway_discovery_never_silently_fallback() {
        let no_gw_eth = mk_adapter(
            "Ethernet",
            10,
            InterfaceKind::Ethernet,
            true,
            Some(Ipv4Addr::new(192, 168, 1, 10)),
            None,
            15,
        );
        let wifi = mk_adapter(
            "WLAN",
            20,
            InterfaceKind::Wifi,
            true,
            Some(Ipv4Addr::new(192, 168, 2, 20)),
            Some(Ipv4Addr::new(192, 168, 2, 1)),
            25,
        );
        let adapters = vec![no_gw_eth, wifi];

        // Return `None` when `SpecificInterface` has no gateway, never borrow WLAN
        assert_eq!(
            discover_primary_gateway_with_os_hint(
                &adapters,
                &EgressPolicy::SpecificInterface("Ethernet".into()),
                Some(20),
            ),
            None
        );

        // `FollowSystem` must obey the OS best-route index (10 -> None, 20 -> WLAN)
        assert_eq!(
            discover_primary_gateway_with_os_hint(&adapters, &EgressPolicy::FollowSystem, Some(10)),
            None
        );
        assert_eq!(
            discover_primary_gateway_with_os_hint(&adapters, &EgressPolicy::FollowSystem, Some(20)),
            Some((Ipv4Addr::new(192, 168, 2, 20), Ipv4Addr::new(192, 168, 2, 1)))
        );
    }

    #[test]
    fn specific_interface_fails_explicitly_when_missing_or_down() {
        let adapters = vec![
            mk_adapter(
                "Ethernet",
                1,
                InterfaceKind::Ethernet,
                false,
                Some(Ipv4Addr::new(192, 168, 1, 10)),
                Some(Ipv4Addr::new(192, 168, 1, 1)),
                15,
            ),
            mk_adapter(
                "WLAN",
                2,
                InterfaceKind::Wifi,
                true,
                Some(Ipv4Addr::new(192, 168, 1, 20)),
                Some(Ipv4Addr::new(192, 168, 1, 1)),
                25,
            ),
        ];
        let err_down =
            select_egress(&EgressPolicy::SpecificInterface("Ethernet".into()), &adapters, None, None)
                .unwrap_err();
        assert!(err_down.contains("未连接"));

        let err_missing =
            select_egress(&EgressPolicy::SpecificInterface("NoSuchNic".into()), &adapters, None, None)
                .unwrap_err();
        assert!(err_missing.contains("不存在"));

        let ok = select_egress(&EgressPolicy::SpecificInterface("WLAN".into()), &adapters, None, None)
            .unwrap();
        assert_eq!(ok.bind_interface_arg.as_deref(), Some("WLAN"));
    }

    #[test]
    fn bound_tcp_gateway_probe_measures_real_rtt_on_reachable_target() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let q = probe_gateway_tcp_bound(
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::LOCALHOST,
            &[port],
            3,
            Duration::from_millis(300),
        );
        assert!(q.gateway_probed);
        assert!(q.gateway_reachable);
        assert!(q.rtt_ms.is_some());
        assert_eq!(q.loss_pct, Some(0.0));
        drop(listener);
    }
}
