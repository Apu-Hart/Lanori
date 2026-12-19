//! Pure-Rust automatic port mapping manager:
//! - PCP (RFC 6887) MAP and nonce-preserving renewal
//! - NAT-PMP (RFC 6886) UDP/TCP mapping
//! - UPnP IGD (`WANIPConnection` / `WANPPPConnection`) SSDP discovery and bounded SOAP XML
//!
//! Security and lifecycle invariants:
//! 1. Strictly opt-in, send no packets until `authorized == true`
//! 2. Map only `VerifiedEasyTierEndpoint`, rejecting `<1024`, Minecraft 25565, EasyTier RPC, HostRoom TLS, and LAN game ports
//! 3. Bind all mapping sockets to the active egress adapter's `local_ip`
//! 4. Preserve the router's actual short lease duration without inflating it
//! 5. Keep verification stages strictly separate: `RouterAccepted` never implies `PublicReachable` or `PeerAuthenticated`
//! 6. Return `Err` from `release_port_mapping` on router rejection or timeout

use rand_core::{OsRng, TryRngCore};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream, UdpSocket};

pub const DEFAULT_LEASE_SECS: u32 = 1800;
const MAX_HTTP_RESPONSE_BYTES: usize = 64 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const DELETE_TIMEOUT: Duration = Duration::from_millis(1200);
const FORBIDDEN_MINECRAFT_PORT: u16 = 25565;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MappingProtocol {
    Pcp,
    NatPmp,
    UpnpIgd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportProto {
    Udp,
    Tcp,
}

impl TransportProto {
    fn iana_num(self) -> u8 {
        match self {
            Self::Udp => 17,
            Self::Tcp => 6,
        }
    }

    fn nat_pmp_opcode(self) -> u8 {
        match self {
            Self::Udp => 1,
            Self::Tcp => 2,
        }
    }

    fn upnp_name(self) -> &'static str {
        match self {
            Self::Udp => "UDP",
            Self::Tcp => "TCP",
        }
    }

    pub fn scheme(self) -> &'static str {
        match self {
            Self::Udp => "udp",
            Self::Tcp => "tcp",
        }
    }
}

/// Whitelisted EasyTier transport listener endpoint allowed for router mapping
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedEasyTierEndpoint {
    pub local_ip: Ipv4Addr,
    pub internal_port: u16,
    pub transport: TransportProto,
    pub listener_url: String,
}

impl VerifiedEasyTierEndpoint {
    pub fn validate(
        listener_url: &str,
        local_ip: Ipv4Addr,
        transport: TransportProto,
        forbidden_ports: &[u16],
    ) -> Result<Self, String> {
        let trimmed = listener_url.trim();
        let expected_prefix = format!("{}://", transport.scheme());
        let rest = trimmed
            .strip_prefix(&expected_prefix)
            .ok_or_else(|| format!("监听地址协议不匹配: {trimmed}"))?;
        let (_, port_str) = rest
            .rsplit_once(':')
            .ok_or_else(|| format!("监听地址缺少端口: {trimmed}"))?;
        let port: u16 = port_str
            .parse()
            .map_err(|_| format!("监听地址端口无效: {trimmed}"))?;
        if port < 1024 || port == FORBIDDEN_MINECRAFT_PORT || forbidden_ports.contains(&port) {
            return Err(format!(
                "拒绝映射受限或非传输端口 {port}（仅允许已认证 EasyTier 传输端口）"
            ));
        }
        if local_ip.is_unspecified() {
            return Err("出口本地 IPv4 无效".into());
        }
        Ok(Self {
            local_ip,
            internal_port: port,
            transport,
            listener_url: trimmed.to_string(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveMapping {
    pub protocol: MappingProtocol,
    pub transport: TransportProto,
    pub gateway: Ipv4Addr,
    pub gateway_port: u16,
    pub local_ip: Ipv4Addr,
    pub internal_port: u16,
    pub external_ip: Ipv4Addr,
    pub external_port: u16,
    pub lease_secs: u32,
    pub acquired_at: Instant,
    pub pcp_nonce: Option<[u8; 12]>,
    pub upnp_control: Option<UpnpEndpoint>,
}

impl ActiveMapping {
    pub fn external_url(&self) -> String {
        format!(
            "{}://{}:{}",
            self.transport.scheme(),
            self.external_ip,
            self.external_port
        )
    }

    /// Renew at 50% of the router's granted lease without inflating short leases
    pub fn needs_renewal(&self) -> bool {
        let half = (self.lease_secs / 2).max(1) as u64;
        self.acquired_at.elapsed() >= Duration::from_secs(half)
    }

    pub fn is_expired(&self) -> bool {
        self.acquired_at.elapsed() >= Duration::from_secs(self.lease_secs as u64)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpnpEndpoint {
    pub host: Ipv4Addr,
    pub port: u16,
    pub control_path: String,
    pub service_type: String,
}

/// External reachability proof required to promote from `RouterAccepted` to `PublicReachable`
/// Reachability evidence must match the mapped public port, public IP match alone is not enough
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExternalReachabilityProof {
    pub observed_public_ip: Ipv4Addr,
    pub observed_external_port: u16,
    pub port_probe_confirmed: bool,
}

/// Connection evidence required to promote from `PublicReachable` to `PeerAuthenticated`
/// Requires inbound listener connection (`!is_client`), announced mapping, verified reachability, and non-LAN E2E auth,
/// preventing hole-punched reuse of the same internal port from causing false promotion
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerAuthCorrelation {
    pub peer_id: u32,
    pub conn_id: String,
    pub e2e_authenticated: bool,
    pub is_direct_non_lan: bool,
    pub is_inbound_listener_conn: bool,
    pub mapped_listener_announced: bool,
    pub external_reachability_verified: bool,
    pub matched_mapped_port: bool,
    pub transport: TransportProto,
}

/// Keep the three verification stages distinct so UI and telemetry never overstate reachability
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MappingStage {
    #[default]
    Idle,
    RouterAccepted(ActiveMapping),
    PublicReachable(ActiveMapping),
    PeerAuthenticated(ActiveMapping),
    Failed(String),
}

impl MappingStage {
    pub fn short_label(&self) -> &'static str {
        match self {
            Self::Idle => "未启用",
            Self::RouterAccepted(_) => "路由器已接受（待外部验证）",
            Self::PublicReachable(_) => "外部端口可达已验证",
            Self::PeerAuthenticated(_) => "对端已认证直连",
            Self::Failed(_) => "映射不可用",
        }
    }

    pub fn active_mapping(&self) -> Option<&ActiveMapping> {
        match self {
            Self::RouterAccepted(m)
            | Self::PublicReachable(m)
            | Self::PeerAuthenticated(m) => Some(m),
            Self::Idle | Self::Failed(_) => None,
        }
    }

    pub fn promote_public_reachable(self, proof: ExternalReachabilityProof) -> Self {
        match self {
            Self::RouterAccepted(m)
                if proof.port_probe_confirmed
                    && !is_private_or_cgnat(m.external_ip)
                    && m.external_ip == proof.observed_public_ip
                    && m.external_port == proof.observed_external_port =>
            {
                Self::PublicReachable(m)
            }
            other => other,
        }
    }

    pub fn promote_peer_authenticated(self, corr: &PeerAuthCorrelation) -> Self {
        let verified = |m: &ActiveMapping| {
            !corr.conn_id.is_empty()
                && corr.e2e_authenticated
                && corr.is_direct_non_lan
                && corr.is_inbound_listener_conn
                && corr.mapped_listener_announced
                && corr.external_reachability_verified
                && corr.matched_mapped_port
                && corr.transport == m.transport
                && !is_private_or_cgnat(m.external_ip)
        };
        // Never skip `PublicReachable`, stay in `RouterAccepted` without external reachability proof
        match self {
            Self::PublicReachable(m) if verified(&m) => Self::PeerAuthenticated(m),
            other => other,
        }
    }
}

pub fn validate_mapping_request(
    authorized: bool,
    internal_port: u16,
    lease_secs: u32,
) -> Result<(), String> {
    validate_mapping_request_with_forbidden(authorized, internal_port, lease_secs, &[])
}

pub fn validate_mapping_request_with_forbidden(
    authorized: bool,
    internal_port: u16,
    lease_secs: u32,
    forbidden_ports: &[u16],
) -> Result<(), String> {
    if !authorized {
        return Err("端口映射尚未获得用户授权".into());
    }
    if internal_port < 1024
        || internal_port == FORBIDDEN_MINECRAFT_PORT
        || forbidden_ports.contains(&internal_port)
    {
        return Err(format!(
            "拒绝映射受限或游戏端口 {internal_port}（仅允许映射已认证的 EasyTier 传输端口）"
        ));
    }
    if lease_secs == 0 || lease_secs > 7200 {
        return Err(format!("租期 {lease_secs}s 超出安全范围（1..=7200s）"));
    }
    Ok(())
}

pub fn is_private_or_cgnat(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || (o[0] == 100 && (64..=127).contains(&o[1]))
}

fn bind_ip_for_gateway(local_ip: Ipv4Addr, gateway: Ipv4Addr) -> Ipv4Addr {
    if gateway.is_loopback() {
        Ipv4Addr::LOCALHOST
    } else {
        local_ip
    }
}

async fn bind_udp_for_gateway(local_ip: Ipv4Addr, gateway: Ipv4Addr) -> Result<UdpSocket, String> {
    let bind_ip = bind_ip_for_gateway(local_ip, gateway);
    UdpSocket::bind(SocketAddrV4::new(bind_ip, 0))
        .await
        .map_err(|e| format!("port-map udp bind {bind_ip} failed: {e}"))
}

async fn connect_tcp_bound(
    local_ip: Ipv4Addr,
    host: Ipv4Addr,
    port: u16,
) -> Result<TcpStream, String> {
    let bind_ip = bind_ip_for_gateway(local_ip, host);
    let sock = TcpSocket::new_v4().map_err(|e| format!("upnp tcp socket failed: {e}"))?;
    sock.bind(SocketAddr::V4(SocketAddrV4::new(bind_ip, 0)))
        .map_err(|e| format!("upnp tcp bind {bind_ip} failed: {e}"))?;
    tokio::time::timeout(IO_TIMEOUT, sock.connect(SocketAddr::V4(SocketAddrV4::new(host, port))))
        .await
        .map_err(|_| "upnp http connect timeout".to_string())?
        .map_err(|e| format!("upnp http connect failed: {e}"))
}

/// Request a gateway mapping for a verified endpoint in PCP -> NAT-PMP -> UPnP IGD order
pub async fn acquire_verified_port_mapping(
    authorized: bool,
    gateway: Ipv4Addr,
    endpoint: &VerifiedEasyTierEndpoint,
    lease_secs: u32,
    forbidden_ports: &[u16],
) -> Result<MappingStage, String> {
    validate_mapping_request_with_forbidden(
        authorized,
        endpoint.internal_port,
        lease_secs,
        forbidden_ports,
    )?;
    if !gateway.is_loopback() && endpoint.local_ip.is_loopback() {
        return Err("拒绝使用回环地址向真实网关发起端口映射".into());
    }

    if let Ok(m) = pcp_map(
        gateway,
        5351,
        endpoint.local_ip,
        endpoint.internal_port,
        endpoint.transport,
        lease_secs,
    )
    .await
    {
        return Ok(MappingStage::RouterAccepted(m));
    }
    if let Ok(m) = nat_pmp_map(
        gateway,
        5351,
        endpoint.local_ip,
        endpoint.internal_port,
        endpoint.transport,
        lease_secs,
    )
    .await
    {
        return Ok(MappingStage::RouterAccepted(m));
    }
    if let Ok(upnp_ep) = discover_upnp_gateway(gateway, endpoint.local_ip).await {
        if let Ok(m) = upnp_add_mapping(
            &upnp_ep,
            endpoint.local_ip,
            endpoint.internal_port,
            endpoint.transport,
            lease_secs,
        )
        .await
        {
            return Ok(MappingStage::RouterAccepted(m));
        }
    }

    Err("路由器未响应 PCP / NAT-PMP / UPnP 映射请求".into())
}

/// Renew an active mapping, reusing the original 96-bit PCP nonce (RFC 6887 §11.2)
pub async fn renew_port_mapping(
    authorized: bool,
    existing: &ActiveMapping,
    lease_secs: u32,
    forbidden_ports: &[u16],
) -> Result<MappingStage, String> {
    validate_mapping_request_with_forbidden(
        authorized,
        existing.internal_port,
        lease_secs,
        forbidden_ports,
    )?;
    match existing.protocol {
        MappingProtocol::Pcp => {
            let m = pcp_renew(existing, lease_secs).await?;
            Ok(MappingStage::RouterAccepted(m))
        }
        MappingProtocol::NatPmp => {
            let m = nat_pmp_map(
                existing.gateway,
                existing.gateway_port,
                existing.local_ip,
                existing.internal_port,
                existing.transport,
                lease_secs,
            )
            .await?;
            Ok(MappingStage::RouterAccepted(m))
        }
        MappingProtocol::UpnpIgd => {
            let Some(ep) = &existing.upnp_control else {
                return Err("缺少 UPnP 控制端点，无法续期".into());
            };
            let m = upnp_add_mapping(
                ep,
                existing.local_ip,
                existing.internal_port,
                existing.transport,
                lease_secs,
            )
            .await?;
            Ok(MappingStage::RouterAccepted(m))
        }
    }
}

pub async fn release_port_mapping(mapping: &ActiveMapping) -> Result<(), String> {
    match mapping.protocol {
        MappingProtocol::Pcp => {
            let nonce = mapping
                .pcp_nonce
                .ok_or_else(|| "PCP 映射缺少原始 nonce，无法安全释放".to_string())?;
            pcp_delete(
                mapping.gateway,
                mapping.gateway_port,
                mapping.local_ip,
                mapping.internal_port,
                mapping.transport,
                nonce,
            )
            .await
        }
        MappingProtocol::NatPmp => {
            nat_pmp_delete(
                mapping.gateway,
                mapping.gateway_port,
                mapping.local_ip,
                mapping.internal_port,
                mapping.transport,
            )
            .await
        }
        MappingProtocol::UpnpIgd => {
            let Some(ep) = &mapping.upnp_control else {
                return Err("UPnP 映射缺少控制端点，无法释放".into());
            };
            upnp_delete_mapping(ep, mapping.local_ip, mapping.external_port, mapping.transport)
                .await
        }
    }
}

// PCP (RFC 6887)

fn ipv4_to_mapped_v6_bytes(ip: Ipv4Addr) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[10] = 0xff;
    out[11] = 0xff;
    out[12..16].copy_from_slice(&ip.octets());
    out
}

fn mapped_v6_bytes_to_ipv4(bytes: &[u8]) -> Option<Ipv4Addr> {
    if bytes.len() != 16 {
        return None;
    }
    if bytes[..10].iter().all(|&b| b == 0) && bytes[10] == 0xff && bytes[11] == 0xff {
        Some(Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]))
    } else {
        None
    }
}

pub async fn pcp_map(
    gateway: Ipv4Addr,
    gateway_port: u16,
    local_ip: Ipv4Addr,
    internal_port: u16,
    transport: TransportProto,
    lease_secs: u32,
) -> Result<ActiveMapping, String> {
    let mut nonce = [0u8; 12];
    OsRng
        .try_fill_bytes(&mut nonce)
        .map_err(|e| format!("pcp nonce rng failed: {e}"))?;
    pcp_map_with_nonce(
        gateway,
        gateway_port,
        local_ip,
        internal_port,
        internal_port,
        Ipv4Addr::UNSPECIFIED,
        transport,
        lease_secs,
        nonce,
    )
    .await
}

pub async fn pcp_renew(existing: &ActiveMapping, lease_secs: u32) -> Result<ActiveMapping, String> {
    let nonce = existing
        .pcp_nonce
        .ok_or_else(|| "PCP 续期缺少原始 96 位 nonce".to_string())?;
    pcp_map_with_nonce(
        existing.gateway,
        existing.gateway_port,
        existing.local_ip,
        existing.internal_port,
        existing.external_port,
        existing.external_ip,
        existing.transport,
        lease_secs,
        nonce,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn pcp_map_with_nonce(
    gateway: Ipv4Addr,
    gateway_port: u16,
    local_ip: Ipv4Addr,
    internal_port: u16,
    suggested_ext_port: u16,
    suggested_ext_ip: Ipv4Addr,
    transport: TransportProto,
    lease_secs: u32,
    nonce: [u8; 12],
) -> Result<ActiveMapping, String> {
    let mut req = [0u8; 60];
    req[0] = 2; // PCP 版本 2
    req[1] = 1; // MAP 操作码（R=0）
    req[4..8].copy_from_slice(&lease_secs.to_be_bytes());
    req[8..24].copy_from_slice(&ipv4_to_mapped_v6_bytes(local_ip));
    req[24..36].copy_from_slice(&nonce);
    req[36] = transport.iana_num();
    req[40..42].copy_from_slice(&internal_port.to_be_bytes());
    req[42..44].copy_from_slice(&suggested_ext_port.to_be_bytes());
    req[44..60].copy_from_slice(&ipv4_to_mapped_v6_bytes(suggested_ext_ip));

    let sock = bind_udp_for_gateway(local_ip, gateway).await?;
    let target = SocketAddr::V4(SocketAddrV4::new(gateway, gateway_port));
    sock.send_to(&req, target)
        .await
        .map_err(|e| format!("pcp send failed: {e}"))?;

    let mut buf = [0u8; 128];
    let (n, from) = tokio::time::timeout(IO_TIMEOUT, sock.recv_from(&mut buf))
        .await
        .map_err(|_| "pcp timeout".to_string())?
        .map_err(|e| format!("pcp recv failed: {e}"))?;
    if from.ip() != IpAddr::V4(gateway) || from.port() != gateway_port {
        return Err("pcp response from unexpected source endpoint".into());
    }
    if n < 60 || buf[0] != 2 || buf[1] != (0x80 | 1) {
        return Err("invalid pcp response header".into());
    }
    if buf[3] != 0 {
        return Err(format!("pcp server rejected mapping with code {}", buf[3]));
    }
    if buf[24..36] != nonce {
        return Err("pcp nonce mismatch".into());
    }
    if buf[36] != transport.iana_num() {
        return Err("pcp response protocol mismatch".into());
    }
    let resp_int_port = u16::from_be_bytes([buf[40], buf[41]]);
    if resp_int_port != internal_port {
        return Err("pcp response internal port mismatch".into());
    }
    let raw_lease = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if raw_lease == 0 {
        return Err("pcp server returned zero lease lifetime".into());
    }
    // Keep the router's short lease, cap only the upper bound at 7200s
    let granted_lease = raw_lease.min(7200);
    let ext_port = u16::from_be_bytes([buf[42], buf[43]]);
    let ext_ip = mapped_v6_bytes_to_ipv4(&buf[44..60])
        .ok_or_else(|| "pcp assigned non-ipv4 external address".to_string())?;
    if ext_port == 0 || ext_ip.is_unspecified() {
        return Err("pcp returned zero external endpoint".into());
    }

    Ok(ActiveMapping {
        protocol: MappingProtocol::Pcp,
        transport,
        gateway,
        gateway_port,
        local_ip,
        internal_port,
        external_ip: ext_ip,
        external_port: ext_port,
        lease_secs: granted_lease,
        acquired_at: Instant::now(),
        pcp_nonce: Some(nonce),
        upnp_control: None,
    })
}

pub async fn pcp_delete(
    gateway: Ipv4Addr,
    gateway_port: u16,
    local_ip: Ipv4Addr,
    internal_port: u16,
    transport: TransportProto,
    nonce: [u8; 12],
) -> Result<(), String> {
    let mut req = [0u8; 60];
    req[0] = 2;
    req[1] = 1;
    // Per RFC 6887 §11.1, lifetime = 0 deletes the mapping
    req[8..24].copy_from_slice(&ipv4_to_mapped_v6_bytes(local_ip));
    req[24..36].copy_from_slice(&nonce);
    req[36] = transport.iana_num();
    req[40..42].copy_from_slice(&internal_port.to_be_bytes());
    req[44..60].copy_from_slice(&ipv4_to_mapped_v6_bytes(Ipv4Addr::UNSPECIFIED));

    let sock = bind_udp_for_gateway(local_ip, gateway).await?;
    sock.send_to(&req, SocketAddr::V4(SocketAddrV4::new(gateway, gateway_port)))
        .await
        .map_err(|e| format!("pcp delete send failed: {e}"))?;
    let mut buf = [0u8; 128];
    let (n, from) = tokio::time::timeout(DELETE_TIMEOUT, sock.recv_from(&mut buf))
        .await
        .map_err(|_| "pcp delete timeout (router did not confirm release)".to_string())?
        .map_err(|e| format!("pcp delete recv failed: {e}"))?;
    if from.ip() != IpAddr::V4(gateway) || from.port() != gateway_port {
        return Err("pcp delete response from unexpected source".into());
    }
    if n < 60 || buf[0] != 2 || buf[1] != (0x80 | 1) {
        return Err("invalid pcp delete response header".into());
    }
    if buf[24..36] != nonce {
        return Err("pcp delete nonce mismatch".into());
    }
    if buf[3] != 0 {
        return Err(format!("pcp delete rejected with code {}", buf[3]));
    }
    Ok(())
}

// NAT-PMP (RFC 6886)

pub async fn nat_pmp_map(
    gateway: Ipv4Addr,
    gateway_port: u16,
    local_ip: Ipv4Addr,
    internal_port: u16,
    transport: TransportProto,
    lease_secs: u32,
) -> Result<ActiveMapping, String> {
    let sock = bind_udp_for_gateway(local_ip, gateway).await?;
    let target = SocketAddr::V4(SocketAddrV4::new(gateway, gateway_port));

    sock.send_to(&[0u8, 0u8], target)
        .await
        .map_err(|e| format!("nat-pmp ext-ip send failed: {e}"))?;
    let mut ip_buf = [0u8; 32];
    let (n, from) = tokio::time::timeout(IO_TIMEOUT, sock.recv_from(&mut ip_buf))
        .await
        .map_err(|_| "nat-pmp ext-ip timeout".to_string())?
        .map_err(|e| format!("nat-pmp ext-ip recv failed: {e}"))?;
    if from.ip() != IpAddr::V4(gateway)
        || from.port() != gateway_port
        || n < 12
        || ip_buf[0] != 0
        || ip_buf[1] != 128
    {
        return Err("invalid nat-pmp external ip response".into());
    }
    let rc = u16::from_be_bytes([ip_buf[2], ip_buf[3]]);
    if rc != 0 {
        return Err(format!("nat-pmp external ip rejected with code {rc}"));
    }
    let ext_ip = Ipv4Addr::new(ip_buf[8], ip_buf[9], ip_buf[10], ip_buf[11]);

    let mut req = [0u8; 12];
    req[0] = 0;
    req[1] = transport.nat_pmp_opcode();
    req[4..6].copy_from_slice(&internal_port.to_be_bytes());
    req[6..8].copy_from_slice(&internal_port.to_be_bytes());
    req[8..12].copy_from_slice(&lease_secs.to_be_bytes());

    sock.send_to(&req, target)
        .await
        .map_err(|e| format!("nat-pmp map send failed: {e}"))?;
    let mut map_buf = [0u8; 32];
    let (n, from) = tokio::time::timeout(IO_TIMEOUT, sock.recv_from(&mut map_buf))
        .await
        .map_err(|_| "nat-pmp map timeout".to_string())?
        .map_err(|e| format!("nat-pmp map recv failed: {e}"))?;
    if from.ip() != IpAddr::V4(gateway)
        || from.port() != gateway_port
        || n < 16
        || map_buf[0] != 0
        || map_buf[1] != (128 + transport.nat_pmp_opcode())
    {
        return Err("invalid nat-pmp mapping response".into());
    }
    let map_rc = u16::from_be_bytes([map_buf[2], map_buf[3]]);
    if map_rc != 0 {
        return Err(format!("nat-pmp mapping rejected with code {map_rc}"));
    }
    let resp_int_port = u16::from_be_bytes([map_buf[8], map_buf[9]]);
    if resp_int_port != internal_port {
        return Err("nat-pmp response internal port mismatch".into());
    }
    let ext_port = u16::from_be_bytes([map_buf[10], map_buf[11]]);
    let raw_lease = u32::from_be_bytes([map_buf[12], map_buf[13], map_buf[14], map_buf[15]]);
    if raw_lease == 0 {
        return Err("nat-pmp server returned zero lease lifetime".into());
    }
    let granted_lease = raw_lease.min(7200);
    if ext_port == 0 || ext_ip.is_unspecified() {
        return Err("nat-pmp returned zero external endpoint".into());
    }

    Ok(ActiveMapping {
        protocol: MappingProtocol::NatPmp,
        transport,
        gateway,
        gateway_port,
        local_ip,
        internal_port,
        external_ip: ext_ip,
        external_port: ext_port,
        lease_secs: granted_lease,
        acquired_at: Instant::now(),
        pcp_nonce: None,
        upnp_control: None,
    })
}

pub async fn nat_pmp_delete(
    gateway: Ipv4Addr,
    gateway_port: u16,
    local_ip: Ipv4Addr,
    internal_port: u16,
    transport: TransportProto,
) -> Result<(), String> {
    let mut req = [0u8; 12];
    req[0] = 0;
    req[1] = transport.nat_pmp_opcode();
    req[4..6].copy_from_slice(&internal_port.to_be_bytes());
    let sock = bind_udp_for_gateway(local_ip, gateway).await?;
    sock.send_to(&req, SocketAddr::V4(SocketAddrV4::new(gateway, gateway_port)))
        .await
        .map_err(|e| format!("nat-pmp delete send failed: {e}"))?;
    let mut buf = [0u8; 32];
    let (n, from) = tokio::time::timeout(DELETE_TIMEOUT, sock.recv_from(&mut buf))
        .await
        .map_err(|_| "nat-pmp delete timeout (router did not confirm release)".to_string())?
        .map_err(|e| format!("nat-pmp delete recv failed: {e}"))?;
    if from.ip() != IpAddr::V4(gateway)
        || from.port() != gateway_port
        || n < 16
        || buf[0] != 0
        || buf[1] != (128 + transport.nat_pmp_opcode())
    {
        return Err("invalid nat-pmp delete response".into());
    }
    let rc = u16::from_be_bytes([buf[2], buf[3]]);
    if rc != 0 {
        return Err(format!("nat-pmp delete rejected with code {rc}"));
    }
    let remaining_lease = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);
    if remaining_lease != 0 {
        return Err(format!("nat-pmp delete returned non-zero lease {remaining_lease}s"));
    }
    Ok(())
}

// UPnP IGD (SSDP discovery and bounded SOAP XML)

pub fn validate_upnp_location_url(
    raw_url: &str,
    expected_gateway: Ipv4Addr,
) -> Result<(Ipv4Addr, u16, String), String> {
    let trimmed = raw_url.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| "UPnP LOCATION 必须为 http:// 协议".to_string())?;
    let (host_port, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (rest, "/".to_string()),
    };
    let (host_str, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => {
            let parsed_port = p
                .parse::<u16>()
                .map_err(|_| "UPnP LOCATION 端口无效".to_string())?;
            (h, parsed_port)
        }
        None => (host_port, 80u16),
    };
    let host_ip: Ipv4Addr = host_str
        .parse()
        .map_err(|_| "UPnP LOCATION 主机必须为 IPv4 网关地址".to_string())?;
    if host_ip != expected_gateway {
        return Err(format!(
            "拒绝非网关 UPnP 控制地址 {host_ip}（预期网关 {expected_gateway}）"
        ));
    }
    if path.contains('\r') || path.contains('\n') || path.len() > 512 {
        return Err("UPnP 控制路径包含非法字符或超长".into());
    }
    Ok((host_ip, port, path))
}

async fn discover_upnp_gateway(gateway: Ipv4Addr, local_ip: Ipv4Addr) -> Result<UpnpEndpoint, String> {
    let sock = bind_udp_for_gateway(local_ip, gateway).await?;
    let msearch = concat!(
        "M-SEARCH * HTTP/1.1\r\n",
        "HOST: 239.255.255.250:1900\r\n",
        "MAN: \"ssdp:discover\"\r\n",
        "MX: 2\r\n",
        "ST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\r\n"
    );
    let _ = sock
        .send_to(
            msearch.as_bytes(),
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900)),
        )
        .await;

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut buf = [0u8; 4096];
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        let Ok(Ok((n, from))) = tokio::time::timeout(rem, sock.recv_from(&mut buf)).await else {
            break;
        };
        if from.ip() != IpAddr::V4(gateway) {
            continue;
        }
        let text = String::from_utf8_lossy(&buf[..n]);
        if let Some(loc) = extract_header(&text, "location") {
            let (host, port, desc_path) = validate_upnp_location_url(&loc, gateway)?;
            let xml = http_exchange(local_ip, host, port, "GET", &desc_path, None, None).await?;
            if let Some((svc, ctrl_path)) = parse_igd_service_control(&xml) {
                return Ok(UpnpEndpoint {
                    host,
                    port,
                    control_path: normalize_control_path(&ctrl_path)?,
                    service_type: svc,
                });
            }
        }
    }
    Err("未发现可信 UPnP IGD 网关".into())
}

fn extract_header(http: &str, name_lower: &str) -> Option<String> {
    for line in http.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case(name_lower) {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

fn normalize_control_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.contains("://") {
        let after_scheme = trimmed
            .strip_prefix("http://")
            .ok_or_else(|| "UPnP controlURL 协议非法".to_string())?;
        let (_, path) = after_scheme
            .split_once('/')
            .ok_or_else(|| "UPnP controlURL 缺少路径".to_string())?;
        let p = format!("/{path}");
        if p.contains('\r') || p.contains('\n') || p.len() > 512 {
            return Err("UPnP controlURL 非法".into());
        }
        return Ok(p);
    }
    let p = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };
    if p.contains('\r') || p.contains('\n') || p.len() > 512 {
        return Err("UPnP controlURL 非法".into());
    }
    Ok(p)
}

pub fn parse_igd_service_control(xml: &str) -> Option<(String, String)> {
    const TARGETS: &[&str] = &[
        "urn:schemas-upnp-org:service:WANIPConnection:2",
        "urn:schemas-upnp-org:service:WANIPConnection:1",
        "urn:schemas-upnp-org:service:WANPPPConnection:1",
    ];
    for svc in TARGETS {
        if let Some(pos) = xml.find(svc) {
            let tail = &xml[pos..];
            let end_service = tail.find("</service>").unwrap_or(tail.len());
            let block = &tail[..end_service];
            if let Some(ctrl) = extract_xml_tag(block, "controlURL") {
                return Some(((*svc).to_string(), ctrl));
            }
        }
    }
    None
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)?;
    Some(xml[start..start + end].trim().to_string())
}

async fn http_exchange(
    local_ip: Ipv4Addr,
    host: Ipv4Addr,
    port: u16,
    method: &str,
    path: &str,
    soap_action: Option<&str>,
    body: Option<&str>,
) -> Result<String, String> {
    let mut stream = connect_tcp_bound(local_ip, host, port).await?;
    let payload = body.unwrap_or("");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n"
    );
    if let Some(action) = soap_action {
        req.push_str(&format!(
            "Content-Type: text/xml; charset=\"utf-8\"\r\nSOAPAction: \"{action}\"\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    req.push_str("\r\n");
    req.push_str(payload);

    tokio::time::timeout(IO_TIMEOUT, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| "upnp http write timeout".to_string())?
        .map_err(|e| format!("upnp http write failed: {e}"))?;

    let mut resp = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        let n = tokio::time::timeout(IO_TIMEOUT, stream.read(&mut chunk))
            .await
            .map_err(|_| "upnp http read timeout".to_string())?
            .map_err(|e| format!("upnp http read failed: {e}"))?;
        if n == 0 {
            break;
        }
        if resp.len() + n > MAX_HTTP_RESPONSE_BYTES {
            return Err("UPnP 响应超过安全体积上限 (64 KiB)".into());
        }
        resp.extend_from_slice(&chunk[..n]);
    }
    let text = String::from_utf8_lossy(&resp).into_owned();
    let status_line = text.lines().next().unwrap_or("");
    if !status_line.contains("200") {
        return Err(format!("UPnP HTTP 非 200 响应: {status_line}"));
    }
    Ok(text)
}

pub async fn upnp_add_mapping(
    ep: &UpnpEndpoint,
    local_ip: Ipv4Addr,
    internal_port: u16,
    transport: TransportProto,
    lease_secs: u32,
) -> Result<ActiveMapping, String> {
    let add_body = format!(
        "<?xml version=\"1.0\"?>\
        <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
        <s:Body><u:AddPortMapping xmlns:u=\"{svc}\">\
        <NewRemoteHost></NewRemoteHost>\
        <NewExternalPort>{internal_port}</NewExternalPort>\
        <NewProtocol>{proto}</NewProtocol>\
        <NewInternalPort>{internal_port}</NewInternalPort>\
        <NewInternalClient>{local_ip}</NewInternalClient>\
        <NewEnabled>1</NewEnabled>\
        <NewPortMappingDescription>Lanori</NewPortMappingDescription>\
        <NewLeaseDuration>{lease_secs}</NewLeaseDuration>\
        </u:AddPortMapping></s:Body></s:Envelope>",
        svc = ep.service_type,
        proto = transport.upnp_name(),
    );
    let add_action = format!("{}#AddPortMapping", ep.service_type);
    let _ = http_exchange(
        local_ip,
        ep.host,
        ep.port,
        "POST",
        &ep.control_path,
        Some(&add_action),
        Some(&add_body),
    )
    .await?;

    let ip_body = format!(
        "<?xml version=\"1.0\"?>\
        <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
        <s:Body><u:GetExternalIPAddress xmlns:u=\"{svc}\"></u:GetExternalIPAddress></s:Body></s:Envelope>",
        svc = ep.service_type
    );
    let ip_action = format!("{}#GetExternalIPAddress", ep.service_type);
    let ip_resp = http_exchange(
        local_ip,
        ep.host,
        ep.port,
        "POST",
        &ep.control_path,
        Some(&ip_action),
        Some(&ip_body),
    )
    .await?;
    let ext_ip: Ipv4Addr = extract_xml_tag(&ip_resp, "NewExternalIPAddress")
        .ok_or_else(|| "UPnP 未返回外部 IP 地址".to_string())?
        .parse()
        .map_err(|_| "UPnP 返回的外部 IP 无效".to_string())?;
    if ext_ip.is_unspecified() || ext_ip.is_loopback() {
        return Err("UPnP 返回了无效的外部 IP".into());
    }

    Ok(ActiveMapping {
        protocol: MappingProtocol::UpnpIgd,
        transport,
        gateway: ep.host,
        gateway_port: ep.port,
        local_ip,
        internal_port,
        external_ip: ext_ip,
        external_port: internal_port,
        lease_secs: lease_secs.min(7200),
        acquired_at: Instant::now(),
        pcp_nonce: None,
        upnp_control: Some(ep.clone()),
    })
}

pub async fn upnp_delete_mapping(
    ep: &UpnpEndpoint,
    local_ip: Ipv4Addr,
    external_port: u16,
    transport: TransportProto,
) -> Result<(), String> {
    let del_body = format!(
        "<?xml version=\"1.0\"?>\
        <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
        <s:Body><u:DeletePortMapping xmlns:u=\"{svc}\">\
        <NewRemoteHost></NewRemoteHost>\
        <NewExternalPort>{external_port}</NewExternalPort>\
        <NewProtocol>{proto}</NewProtocol>\
        </u:DeletePortMapping></s:Body></s:Envelope>",
        svc = ep.service_type,
        proto = transport.upnp_name(),
    );
    let action = format!("{}#DeletePortMapping", ep.service_type);
    let _ = http_exchange(
        local_ip,
        ep.host,
        ep.port,
        "POST",
        &ep.control_path,
        Some(&action),
        Some(&del_body),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };
    use tokio::net::TcpListener;

    #[test]
    fn rejects_mapping_without_user_consent_or_on_forbidden_ports() {
        assert!(validate_mapping_request(false, 11010, 1800).is_err());
        assert!(validate_mapping_request(true, 25565, 1800).is_err());
        assert!(validate_mapping_request(true, 443, 1800).is_err());
        assert!(validate_mapping_request(true, 11010, 0).is_err());
        assert!(validate_mapping_request(true, 11010, 1800).is_ok());

        // `VerifiedEasyTierEndpoint` must reject EasyTier RPC, HostRoom TLS, and Minecraft LAN ports
        let forbidden = [15888u16, 42111, 51234];
        assert!(
            VerifiedEasyTierEndpoint::validate(
                "udp://0.0.0.0:15888",
                Ipv4Addr::new(192, 168, 1, 10),
                TransportProto::Udp,
                &forbidden
            )
            .is_err()
        );
        assert!(
            VerifiedEasyTierEndpoint::validate(
                "udp://0.0.0.0:25565",
                Ipv4Addr::new(192, 168, 1, 10),
                TransportProto::Udp,
                &forbidden
            )
            .is_err()
        );
        assert!(
            VerifiedEasyTierEndpoint::validate(
                "tcp://0.0.0.0:11010",
                Ipv4Addr::new(192, 168, 1, 10),
                TransportProto::Udp,
                &forbidden
            )
            .is_err()
        );
        let ok = VerifiedEasyTierEndpoint::validate(
            "udp://0.0.0.0:11010",
            Ipv4Addr::new(192, 168, 1, 10),
            TransportProto::Udp,
            &forbidden,
        )
        .unwrap();
        assert_eq!(ok.internal_port, 11010);
    }

    #[test]
    fn rejects_untrusted_off_subnet_upnp_control_url() {
        let gw = Ipv4Addr::new(192, 168, 1, 1);
        assert!(validate_upnp_location_url("http://192.168.1.1:5000/rootDesc.xml", gw).is_ok());
        assert!(validate_upnp_location_url("http://192.168.1.99:5000/evil.xml", gw).is_err());
        assert!(validate_upnp_location_url("http://127.0.0.1:8080/admin", gw).is_err());
        assert!(validate_upnp_location_url("https://192.168.1.1/desc.xml", gw).is_err());
    }

    #[test]
    fn public_ip_match_alone_never_promotes_to_public_reachable_when_port_unreachable() {
        let mapping = ActiveMapping {
            protocol: MappingProtocol::Pcp,
            transport: TransportProto::Udp,
            gateway: Ipv4Addr::new(192, 168, 1, 1),
            gateway_port: 5351,
            local_ip: Ipv4Addr::new(192, 168, 1, 10),
            internal_port: 11010,
            external_ip: Ipv4Addr::new(203, 0, 113, 42),
            external_port: 11010,
            lease_secs: 1800,
            acquired_at: Instant::now(),
            pcp_nonce: Some([1u8; 12]),
            upnp_control: None,
        };

        // Stay in `RouterAccepted` when external port probe is unconfirmed, even if IP and port match
        let unconfirmed = MappingStage::RouterAccepted(mapping.clone()).promote_public_reachable(
            ExternalReachabilityProof {
                observed_public_ip: Ipv4Addr::new(203, 0, 113, 42),
                observed_external_port: 11010,
                port_probe_confirmed: false,
            },
        );
        assert!(matches!(unconfirmed, MappingStage::RouterAccepted(_)));

        // Unrelated LAN peers or unverified peers must stay in `RouterAccepted`
        let lan_peer = unconfirmed.clone().promote_peer_authenticated(&PeerAuthCorrelation {
            peer_id: 7,
            conn_id: "conn-lan".into(),
            e2e_authenticated: true,
            is_direct_non_lan: false,
            is_inbound_listener_conn: true,
            mapped_listener_announced: true,
            external_reachability_verified: false,
            matched_mapped_port: true,
            transport: TransportProto::Udp,
        });
        assert!(matches!(lan_peer, MappingStage::RouterAccepted(_)));

        // Inbound non-LAN E2E peers cannot skip `PublicReachable` without reachability proof
        let skip_attempt = unconfirmed.promote_peer_authenticated(&PeerAuthCorrelation {
            peer_id: 7,
            conn_id: "conn-punch".into(),
            e2e_authenticated: true,
            is_direct_non_lan: true,
            is_inbound_listener_conn: true,
            mapped_listener_announced: true,
            external_reachability_verified: true,
            matched_mapped_port: true,
            transport: TransportProto::Udp,
        });
        assert!(matches!(skip_attempt, MappingStage::RouterAccepted(_)));

        // Promote to `PublicReachable` only after external port probe succeeds
        let reachable = MappingStage::RouterAccepted(mapping).promote_public_reachable(
            ExternalReachabilityProof {
                observed_public_ip: Ipv4Addr::new(203, 0, 113, 42),
                observed_external_port: 11010,
                port_probe_confirmed: true,
            },
        );
        assert!(matches!(reachable, MappingStage::PublicReachable(_)));

        // Outbound connections (`is_inbound_listener_conn = false`) cannot promote even from `PublicReachable`
        let outbound = reachable.clone().promote_peer_authenticated(&PeerAuthCorrelation {
            peer_id: 7,
            conn_id: "conn-out".into(),
            e2e_authenticated: true,
            is_direct_non_lan: true,
            is_inbound_listener_conn: false,
            mapped_listener_announced: true,
            external_reachability_verified: true,
            matched_mapped_port: true,
            transport: TransportProto::Udp,
        });
        assert!(matches!(outbound, MappingStage::PublicReachable(_)));

        // Promote to `PeerAuthenticated` only when all inbound non-LAN E2E checks pass
        let authed = reachable.promote_peer_authenticated(&PeerAuthCorrelation {
            peer_id: 7,
            conn_id: "conn-in-verified".into(),
            e2e_authenticated: true,
            is_direct_non_lan: true,
            is_inbound_listener_conn: true,
            mapped_listener_announced: true,
            external_reachability_verified: true,
            matched_mapped_port: true,
            transport: TransportProto::Udp,
        });
        assert!(matches!(authed, MappingStage::PeerAuthenticated(_)));
    }

    #[tokio::test]
    async fn pcp_renewal_reuses_exact_96bit_nonce_preserves_short_lease_and_detects_port_change() {
        let srv = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = srv.local_addr().unwrap().port();
        let seen_nonces = Arc::new(parking_lot::Mutex::new(Vec::<[u8; 12]>::new()));
        let nonces_c = seen_nonces.clone();

        let task = tokio::spawn(async move {
            let mut buf = [0u8; 128];
            for req_idx in 0..3 {
                let Ok((n, peer)) = srv.recv_from(&mut buf).await else { break };
                assert!(n >= 60 && buf[0] == 2 && buf[1] == 1);
                let mut nonce = [0u8; 12];
                nonce.copy_from_slice(&buf[24..36]);
                nonces_c.lock().push(nonce);

                let req_lease = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                // Keep initial 20s lease (never inflate to 60s), renewal moves external port from 11012 to 42012
                let granted_lease = if req_lease == 0 { 0u32 } else { 20u32 };
                let ext_port: u16 = if req_idx == 1 { 42012 } else { 11012 };

                let mut resp = [0u8; 60];
                resp[0] = 2;
                resp[1] = 0x80 | 1;
                resp[3] = 0;
                resp[4..8].copy_from_slice(&granted_lease.to_be_bytes());
                resp[24..36].copy_from_slice(&nonce);
                resp[36] = buf[36];
                resp[40..42].copy_from_slice(&buf[40..42]);
                resp[42..44].copy_from_slice(&ext_port.to_be_bytes());
                resp[44..60].copy_from_slice(&ipv4_to_mapped_v6_bytes(Ipv4Addr::new(198, 51, 100, 7)));
                let _ = srv.send_to(&resp, peer).await;
            }
        });

        let initial = pcp_map(
            Ipv4Addr::LOCALHOST,
            port,
            Ipv4Addr::new(192, 168, 1, 10),
            11012,
            TransportProto::Udp,
            1800,
        )
        .await
        .unwrap();
        assert_eq!(initial.lease_secs, 20, "short router-granted lease must not be inflated");
        assert_eq!(initial.external_port, 11012);

        let renewed = pcp_renew(&initial, 1800).await.unwrap();
        assert_eq!(renewed.pcp_nonce, initial.pcp_nonce, "PCP renewal must reuse exact 96-bit nonce");
        assert_eq!(renewed.external_port, 42012, "changed external port must be surfaced");
        assert_eq!(renewed.external_url(), "udp://198.51.100.7:42012");

        release_port_mapping(&renewed).await.unwrap();
        task.await.unwrap();

        let nonces = seen_nonces.lock();
        assert_eq!(nonces.len(), 3);
        assert_eq!(nonces[0], nonces[1]);
        assert_eq!(nonces[1], nonces[2]);
    }

    #[tokio::test]
    async fn release_port_mapping_reports_router_rejection_honestly() {
        let srv = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = srv.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 128];
            let Ok((_, peer)) = srv.recv_from(&mut buf).await else { return };
            let mut resp = [0u8; 60];
            resp[0] = 2;
            resp[1] = 0x80 | 1;
            resp[3] = 2; // NOT_AUTHORIZED（未授权）
            resp[24..36].copy_from_slice(&buf[24..36]);
            let _ = srv.send_to(&resp, peer).await;
        });

        let m = ActiveMapping {
            protocol: MappingProtocol::Pcp,
            transport: TransportProto::Udp,
            gateway: Ipv4Addr::LOCALHOST,
            gateway_port: port,
            local_ip: Ipv4Addr::LOCALHOST,
            internal_port: 11010,
            external_ip: Ipv4Addr::new(198, 51, 100, 7),
            external_port: 11010,
            lease_secs: 600,
            acquired_at: Instant::now(),
            pcp_nonce: Some([9u8; 12]),
            upnp_control: None,
        };
        let err = release_port_mapping(&m).await.unwrap_err();
        assert!(err.contains("rejected"), "expected honest rejection error, got: {err}");
        task.await.unwrap();
    }

    #[tokio::test]
    async fn nat_pmp_mock_gateway_maps_and_deletes_cleanly() {
        let srv = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = srv.local_addr().unwrap().port();
        let deleted = Arc::new(AtomicU32::new(0));
        let deleted_c = deleted.clone();

        let task = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            for _ in 0..3 {
                let Ok((n, peer)) = srv.recv_from(&mut buf).await else { break };
                if n == 2 && buf[0] == 0 && buf[1] == 0 {
                    let mut resp = [0u8; 12];
                    resp[1] = 128;
                    resp[8..12].copy_from_slice(&[203, 0, 113, 10]);
                    let _ = srv.send_to(&resp, peer).await;
                } else if n == 12 && buf[0] == 0 && buf[1] == 1 {
                    let int_port = u16::from_be_bytes([buf[4], buf[5]]);
                    let lease = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
                    if lease == 0 {
                        deleted_c.fetch_add(1, Ordering::SeqCst);
                    }
                    let mut resp = [0u8; 16];
                    resp[1] = 129;
                    resp[8..10].copy_from_slice(&int_port.to_be_bytes());
                    resp[10..12]
                        .copy_from_slice(&(if lease == 0 { 0u16 } else { int_port }).to_be_bytes());
                    resp[12..16].copy_from_slice(&lease.to_be_bytes());
                    let _ = srv.send_to(&resp, peer).await;
                }
            }
        });

        let mapping = nat_pmp_map(
            Ipv4Addr::LOCALHOST,
            port,
            Ipv4Addr::new(192, 168, 1, 10),
            11010,
            TransportProto::Udp,
            1800,
        )
        .await
        .unwrap();
        assert_eq!(mapping.external_ip, Ipv4Addr::new(203, 0, 113, 10));
        assert_eq!(mapping.external_port, 11010);
        assert_eq!(mapping.external_url(), "udp://203.0.113.10:11010");

        release_port_mapping(&mapping).await.unwrap();
        task.await.unwrap();
        assert_eq!(deleted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn upnp_mock_gateway_maps_and_deletes_cleanly() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let deleted = Arc::new(AtomicU32::new(0));
        let deleted_c = deleted.clone();

        let task = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let mut req = vec![0u8; 4096];
                let n = s.read(&mut req).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&req[..n]);
                let body = if text.contains("GetExternalIPAddress") {
                    "<NewExternalIPAddress>203.0.113.88</NewExternalIPAddress>"
                } else if text.contains("DeletePortMapping") {
                    deleted_c.fetch_add(1, Ordering::SeqCst);
                    "<u:DeletePortMappingResponse/>"
                } else {
                    "<u:AddPortMappingResponse/>"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let ep = UpnpEndpoint {
            host: Ipv4Addr::LOCALHOST,
            port,
            control_path: "/ctl/IPConn".into(),
            service_type: "urn:schemas-upnp-org:service:WANIPConnection:1".into(),
        };
        let mapping =
            upnp_add_mapping(&ep, Ipv4Addr::new(192, 168, 1, 10), 11015, TransportProto::Udp, 1800)
                .await
                .unwrap();
        assert_eq!(mapping.external_ip, Ipv4Addr::new(203, 0, 113, 88));
        assert_eq!(mapping.external_port, 11015);
        release_port_mapping(&mapping).await.unwrap();
        task.await.unwrap();
        assert_eq!(deleted.load(Ordering::SeqCst), 1);
    }
}
