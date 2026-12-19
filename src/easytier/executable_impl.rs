use crate::easytier::argument::{Argument, PortForward};
use crate::easytier::{EasyTierMember, NatType};
use crate::ports::PortRequest;
use crate::{APP_PATHS, EASYTIER_DIR};
use parking_lot::Mutex;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::net::Ipv4Addr;
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

lazy_static::lazy_static! {
    static ref FACTORY: EasytierFactory = create_factory();
    static ref RELAY_PREFS: Mutex<RelayPreferences> = Mutex::new(load_relay_preferences());
}

struct EasytierFactory {
    dir: PathBuf,
    exe: PathBuf,
    cli: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelayPreferences {
    #[serde(default = "default_relay_prefs_version")]
    pub version: u32,
    pub rate_limit_mib_s: f64,
}

fn default_relay_prefs_version() -> u32 {
    2
}

impl Default for RelayPreferences {
    fn default() -> Self {
        Self {
            version: 2,
            rate_limit_mib_s: 4.0,
        }
    }
}

/// Sync health between the desktop relay view and EasyTier core
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelaySyncState {
    Synced,
    Uncertain,
    SafeStopped,
}

/// Scoped strictly to one active room session, never carried over to the next
#[derive(Clone, Debug, Serialize)]
pub struct RoomRelayAuth {
    pub room_id: String,
    pub consented: bool,
    pub allow_relay: bool,
    pub rate_limit_mib_s: f64,
    pub policy_revision: u64,
    pub sync_state: RelaySyncState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_warning: Option<String>,
}

impl RoomRelayAuth {
    pub fn new_default_denied(room_id: String, rate_limit_mib_s: f64) -> Self {
        Self {
            room_id,
            consented: false,
            allow_relay: false,
            rate_limit_mib_s,
            policy_revision: 0,
            sync_state: RelaySyncState::Synced,
            sync_warning: None,
        }
    }

    pub fn apply_room_decision(
        &mut self,
        target_room_id: &str,
        allow: Option<bool>,
        rate_limit_mib_s: Option<f64>,
        confirm: bool,
    ) -> Result<Self, &'static str> {
        if target_room_id != self.room_id {
            return Err("请求中的房间标识与当前活跃房间不匹配");
        }
        if let Some(rate) = rate_limit_mib_s {
            self.rate_limit_mib_s = clamp_rate_mib_s(rate);
        }
        if let Some(allow_val) = allow {
            if allow_val {
                if !self.consented && !confirm {
                    return Err("当前房间首次开启联机互助需要玩家明确同意");
                }
                self.consented = true;
                self.allow_relay = true;
            } else {
                self.allow_relay = false;
            }
        }
        Ok(self.clone())
    }
}

/// Standard FIPS 180-4 SHA-256 to derive an irreversible room ID from `(network_name, network_secret)` without exposing secrets
pub fn compute_room_id(network_name: &str, network_secret: &str) -> String {
    let mut input = Vec::with_capacity(24 + network_name.len() + network_secret.len());
    input.extend_from_slice(b"terracotta-room-id-v1\0");
    input.extend_from_slice(network_name.as_bytes());
    input.push(0);
    input.extend_from_slice(network_secret.as_bytes());
    hex::encode(sha256_bytes(&input))
}

pub fn sha256_bytes_pub(data: &[u8]) -> [u8; 32] {
    sha256_bytes(data)
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DirectLinkSnapshot {
    pub target_ip: String,
    pub protocol: String,
    pub rtt_ms: Option<f64>,
    pub probe_loss_pct: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub queued_packets: Option<u32>,
    pub selected: bool,
    pub switch_reason: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct RelayRouteSnapshot {
    pub target_ip: String,
    pub next_hop_peer_id: Option<u32>,
    pub relay_ip: Option<String>,
    pub cost: i32,
    pub path_latency_ms: Option<i32>,
    pub display: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct NetworkTelemetry {
    pub room_network: String,
    pub links: Vec<DirectLinkSnapshot>,
    pub relays: Vec<RelayRouteSnapshot>,
    pub recent_events: VecDeque<String>,
    pub relay_runtime: Option<Value>,
    pub relay_sample_time_ms: Option<u64>,
    pub relay_sample_revision: Option<u64>,
    #[serde(skip)]
    pub relay_observation_started: u64,
    #[serde(skip)]
    pub relay_observation_committed: u64,
    pub e2e_status: Option<Value>,
    pub traffic_stats: Option<Value>,
}

impl NetworkTelemetry {
    pub fn cache_relay_status(&mut self, status: &Value, revision: u64) {
        self.relay_runtime = Some(status.clone());
        self.relay_sample_time_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| elapsed.as_millis().try_into().ok());
        self.relay_sample_revision = Some(revision);
    }
}

#[derive(Clone, Copy)]
pub struct RelayObservation {
    revision: u64,
    sequence: u64,
}

impl RelayObservation {
    pub fn begin(
        coord: &Mutex<()>,
        auth: &Mutex<RoomRelayAuth>,
        telemetry: &Mutex<NetworkTelemetry>,
    ) -> Option<Self> {
        let _guard = coord.try_lock()?;
        let revision = auth.lock().policy_revision;
        let mut telemetry = telemetry.lock();
        telemetry.relay_observation_started += 1;
        Some(Self { revision, sequence: telemetry.relay_observation_started })
    }

    // Hold the policy coordinator lock when committing state or failure observations
    pub fn record(self, auth: &RoomRelayAuth, telemetry: &mut NetworkTelemetry, status: Option<&Value>) -> bool {
        if self.revision != auth.policy_revision
            || telemetry.relay_observation_committed >= self.sequence
        {
            return false;
        }
        telemetry.relay_observation_committed = self.sequence;
        if let Some(status) = status {
            telemetry.cache_relay_status(status, self.revision);
        }
        true
    }

    pub fn is_current(self, auth: &RoomRelayAuth, telemetry: &NetworkTelemetry) -> bool {
        self.revision == auth.policy_revision && self.sequence == telemetry.relay_observation_committed
    }
}

pub fn initialize() {
    lazy_static::initialize(&FACTORY);
    lazy_static::initialize(&RELAY_PREFS);
}

fn load_relay_preferences() -> RelayPreferences {
    RelayPreferences {
        rate_limit_mib_s: crate::storage::relay_rate(&APP_PATHS),
        ..RelayPreferences::default()
    }
}

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};

static NEXT_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn validate_rate_mib_s(rate: f64) -> Result<f64, &'static str> {
    if !rate.is_finite() || rate < 0.125 || rate > 32.0 {
        return Err("限速值无效，允许范围为 0.125 至 32 MiB/s");
    }
    Ok(rate)
}

fn clamp_rate_mib_s(rate: f64) -> f64 {
    if !rate.is_finite() {
        return 4.0;
    }
    rate.clamp(0.125, 32.0)
}

pub fn get_relay_preferences() -> RelayPreferences {
    RELAY_PREFS.lock().clone()
}

pub fn update_relay_rate_preference_checked(rate_limit_mib_s: f64) -> Result<RelayPreferences, String> {
    let valid_rate = validate_rate_mib_s(rate_limit_mib_s).map_err(|e| e.to_string())?;
    let mut guard = RELAY_PREFS.lock();
    let candidate = RelayPreferences {
        version: 2,
        rate_limit_mib_s: valid_rate,
    };
    // Persist preferences safely before updating in-memory `RELAY_PREFS`
    crate::storage::save_relay_rate(&APP_PATHS, valid_rate)?;
    *guard = candidate.clone();
    Ok(candidate)
}

pub struct EasyTier {
    process: Arc<Mutex<Child>>,
    rpc: u16,
    cli: PathBuf,
    session_seq: u64,
    session_alive: Arc<AtomicBool>,
    room_id: String,
    room_network: String,
    relay_policy_coord: Arc<Mutex<()>>,
    relay_auth: Arc<Mutex<RoomRelayAuth>>,
    telemetry: Arc<Mutex<NetworkTelemetry>>,
    active_port_mapping: Arc<Mutex<Option<crate::net::port_map::ActiveMapping>>>,
}

fn create_factory() -> EasytierFactory {
    let verified = crate::runtime_assets::ensure_runtime(&APP_PATHS)
        .expect("无法校验或解压内嵌 EasyTier 运行库");
    logging!(
        "Easytier",
        "Verified embedded EasyTier runtime in {}",
        verified.runtime_dir.to_string_lossy()
    );
    EasytierFactory {
        dir: verified.runtime_dir,
        exe: verified.easytier_core,
        cli: verified.easytier_cli,
    }
}

pub fn create(args: Vec<Argument>) -> EasyTier {
    let mut room_network = String::new();
    let mut room_secret = String::new();
    let args = {
        let mut built: Vec<OsString> = Vec::with_capacity((args.len() as f32 * 1.5).floor() as usize);

        macro_rules! push {
                ($($item:expr),* $(,)?) => {
                    built.extend_from_slice(&[$($item.into()),*])
                };
            }
        for arg in args {
            match arg {
                Argument::NoTun => push!["--no-tun"],
                Argument::Compression(method) => push![format!("--compression={}", method)],
                Argument::MultiThread => push!["--multi-thread"],
                Argument::LatencyFirst => push!["--latency-first"],
                Argument::EnableKcpProxy => push!["--enable-kcp-proxy"],
                Argument::PublicServer(server) => push!["-p", server.as_ref()],
                Argument::NetworkName(name) => {
                    room_network = name.to_string();
                    push!["--network-name", name.as_ref()]
                }
                Argument::NetworkSecret(secret) => {
                    room_secret = secret.to_string();
                    push!["--network-secret", secret.as_ref()]
                }
                Argument::Listener { address, proto } => push!["-l", format!("{}://{}", proto.name(), address)],
                Argument::PortForward(PortForward { local, remote, proto }) => push![
                        format!("--port-forward={}://{}/{}", proto.name(), local, remote)
                    ],
                Argument::DHCP => push!["-d"],
                Argument::HostName(name) => push!["--hostname", name.as_ref()],
                Argument::IPv4(address) => push!["--ipv4", address.to_string()],
                Argument::TcpWhitelist(port) => push![format!("--tcp-whitelist={}", port)],
                Argument::UdpWhitelist(port) => push![format!("--udp-whitelist={}", port)],
                Argument::P2POnly => push!["--p2p-only"],
            }
        }
        built
    };

    let session_seq = NEXT_SESSION_SEQ.fetch_add(1, AtomicOrdering::SeqCst);
    let session_alive = Arc::new(AtomicBool::new(true));
    let relay_policy_coord = Arc::new(Mutex::new(()));
    let room_id = compute_room_id(&room_network, &room_secret);
    drop(room_secret);
    let initial_rate = get_relay_preferences().rate_limit_mib_s;
    let relay_auth = Arc::new(Mutex::new(RoomRelayAuth::new_default_denied(
        room_id.clone(),
        initial_rate,
    )));

    let rpc = PortRequest::EasyTierRPC.request();
    let (process, cli) = launch_core(&args, rpc, &room_network);
    logging!("Easytier", "Started EasyTier, pid={}, rpc={}", process.id(), rpc);

    let process = Arc::new(Mutex::new(process));
    let telemetry = Arc::new(Mutex::new(NetworkTelemetry {
        room_network: room_network.clone(),
        ..Default::default()
    }));
    let active_port_mapping: Arc<Mutex<Option<crate::net::port_map::ActiveMapping>>> =
        Arc::new(Mutex::new(None));
    let watched = process.clone();
    let sample_cli = cli.clone();
    let telemetry_writer = telemetry.clone();
    let sampled_room = room_network.clone();
    let sampled_auth = relay_auth.clone();
    let sampled_coord = relay_policy_coord.clone();
    let sampled_alive = session_alive.clone();
    let (mapping_tx, mapping_rx) = std::sync::mpsc::sync_channel(1);
    let port_map_holder = active_port_mapping.clone();
    let mapping_cli = cli.clone();
    let mapping_alive = session_alive.clone();
    thread::spawn(move || maintain_mappings(mapping_cli, rpc, mapping_alive, port_map_holder, mapping_rx));
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(2));
        let mut previous_paths: HashMap<Ipv4Addr, String> = HashMap::new();
        let mut last_route_counts = (0, 0);
        let mut next_route_log = Instant::now();
        let mut missed_samples: u32 = 0;
        loop {
            match watched.lock().try_wait() {
                Ok(None) => {}
                Ok(Some(status)) => {
                    logging!("EasyTier", "Core exited (status {:?})", status.code());
                    return;
                }
                Err(error) => {
                    logging!("EasyTier", "Could not read core status: {}", error);
                    return;
                }
            }

            let observation = RelayObservation::begin(&sampled_coord, &sampled_auth, &telemetry_writer);
            if let Some(CoreTelemetry { peers, relay, e2e, traffic, .. }) =
                query_core_telemetry(&sample_cli, rpc)
            {
                if missed_samples >= 3 {
                    logging!("Link", "Peer route queries recovered");
                }
                missed_samples = 0;
                let link_snapshots: Vec<_> = peers.iter().flat_map(PeerRoute::room_link_snapshots).collect();
                let relay_snapshots = resolve_relays(&peers);
                let counts = (link_snapshots.len(), relay_snapshots.len());
                if counts != last_route_counts || counts != (0, 0) && Instant::now() >= next_route_log {
                    let peak = |metric: fn(&DirectLinkSnapshot) -> Option<f64>| {
                        link_snapshots.iter().filter_map(metric).filter(|value| value.is_finite())
                            .reduce(f64::max).map_or_else(|| "unavailable".into(), |value| format!("{value:.0}"))
                    };
                    logging!("link", "Route sample: direct={}, relay={}, rtt_ms={}, jitter_ms={}, probe_loss_pct={}",
                        counts.0, counts.1, peak(|link| link.rtt_ms), peak(|link| link.jitter_ms),
                        peak(|link| link.probe_loss_pct));
                    last_route_counts = counts;
                    next_route_log = Instant::now() + Duration::from_secs(60);
                }

                let mut current_paths = HashMap::new();
                let mut new_events = Vec::new();
                for peer in &peers {
                    if let Some((address, conn, reason)) = peer.active_path() {
                        let previous = previous_paths.get(&address);
                        if previous != Some(&conn.conn_id) {
                            let reason_text = switch_reason_text(reason);
                            let proto = conn.protocol().unwrap_or("unknown");
                            let line = format!("{} {} · {}", address, proto, reason_text);
                            logging!("link", "Active direct path changed");
                            new_events.push(format!("{} {}", chrono::Local::now().format("%H:%M:%S"), line));
                        }
                        current_paths.insert(address, conn.conn_id.clone());
                    }
                }
                for address in previous_paths.keys().filter(|address| !current_paths.contains_key(address)) {
                    let line = format!("{} 直连暂不可用", address);
                    logging!("link", "Direct path unavailable");
                    new_events.push(format!("{} {}", chrono::Local::now().format("%H:%M:%S"), line));
                }
                previous_paths = current_paths;

                if let Some(observation) = observation
                    && let Some(_coord) = sampled_coord.try_lock()
                {
                    let auth = sampled_auth.lock();
                    let mut snap = telemetry_writer.lock();
                    if sampled_alive.load(AtomicOrdering::SeqCst)
                        && matches!(watched.lock().try_wait(), Ok(None))
                    {
                        let status = relay.as_ref().filter(|value| parse_core_relay_state(value, &sampled_room).is_some());
                        observation.record(&auth, &mut snap, status);
                    }
                }

                let mut snap = telemetry_writer.lock();
                if !sampled_alive.load(AtomicOrdering::SeqCst) {
                    return;
                }
                snap.links = link_snapshots;
                snap.relays = relay_snapshots;
                if let Some(e2e) = &e2e {
                    snap.e2e_status = Some(e2e.clone());
                }
                if let Some(traffic) = traffic {
                    snap.traffic_stats = Some(traffic);
                }
                for ev in new_events {
                    if snap.recent_events.len() >= 8 {
                        snap.recent_events.pop_front();
                    }
                    snap.recent_events.push_back(ev);
                }
                drop(snap);
                let _ = mapping_tx.try_send((peers, e2e));
            } else {
                missed_samples = missed_samples.saturating_add(1);
                if missed_samples == 3 {
                    logging!("Link", @WARN "Three consecutive peer route queries failed");
                }
            }
            thread::sleep(Duration::from_secs(5));
        }
    });

    EasyTier {
        process,
        rpc,
        cli,
        session_seq,
        session_alive,
        room_id,
        room_network,
        relay_policy_coord,
        relay_auth,
        telemetry,
        active_port_mapping,
    }
}

fn maintain_mappings(
    sample_cli: PathBuf,
    rpc: u16,
    sampled_alive: Arc<AtomicBool>,
    port_map_holder: Arc<Mutex<Option<crate::net::port_map::ActiveMapping>>>,
    samples: std::sync::mpsc::Receiver<(Vec<PeerRoute>, Option<Value>)>,
) {
    let mut last_net_epoch: u64 = crate::net::snapshot().network_epoch;
    let mut port_map_retry_after: Option<Instant> = None;
    let mut port_map_backoff_secs: u64 = 15;
    let mut pending_releases: Vec<(crate::net::port_map::ActiveMapping, u8)> = Vec::new();
    while let Ok((peers, e2e_status)) = samples.recv() {
        if !sampled_alive.load(AtomicOrdering::SeqCst) {
            break;
        }
        // Retry previously failed router mapping releases with a bound to clean up stale ports
        if !pending_releases.is_empty() {
            let mut still_pending = Vec::new();
            for (old_map, attempts_left) in pending_releases.drain(..) {
                let rel = crate::secure_room::runtime().block_on(
                    release_with_retry(&old_map, 1),
                );
                if let Err(err) = rel {
                    if attempts_left > 1 {
                        still_pending.push((old_map, attempts_left - 1));
                    } else {
                        logging!("PortMap", "Router did not confirm port mapping removal after retries: {}", err);
                    }
                }
            }
            pending_releases = still_pending;
        }

        // Maintain opt-in port mapping (PCP / NAT-PMP / UPnP IGD) only for verified EasyTier transport endpoints
        let net_snap = crate::net::snapshot();
        let epoch_changed = net_snap.network_epoch != last_net_epoch;
        if epoch_changed {
            last_net_epoch = net_snap.network_epoch;
            port_map_retry_after = None;
            port_map_backoff_secs = 15;
        }
        if !net_snap.port_map_authorized || epoch_changed {
            if let Some(old_map) = port_map_holder.lock().take() {
                let _ = remove_mapped_listener_rpc(&sample_cli, rpc, &old_map.external_url());
                let rel = crate::secure_room::runtime().block_on(
                    release_with_retry(&old_map, 2),
                );
                if let Err(err) = rel {
                    logging!("PortMap", "Router did not confirm port mapping removal; retrying: {}", err);
                    pending_releases.push((old_map, 3));
                }
            }
            if !net_snap.port_map_authorized {
                crate::net::update_port_map_stage(crate::net::port_map::MappingStage::Idle);
                port_map_retry_after = None;
                port_map_backoff_secs = 15;
            }
        }
        if net_snap.port_map_authorized && sampled_alive.load(AtomicOrdering::SeqCst) {
            let retry_ready = port_map_retry_after.map_or(true, |t| Instant::now() >= t);
            let existing_map = port_map_holder.lock().clone();
            let needs_map = existing_map.as_ref().map_or(true, |m| m.needs_renewal());
            let node_info = query_core_node_info(&sample_cli, rpc);
            if needs_map && retry_ready {
                if let Some((local_ip, gw_ip)) =
                    crate::net::egress::discover_primary_gateway(&net_snap.adapters, &net_snap.policy)
                {
                    let mut forbidden = net_snap.forbidden_game_ports.clone();
                    forbidden.push(rpc);
                    if let Some(verified_ep) = node_info.as_ref().and_then(|info| {
                        select_verified_udp_endpoint(&info.listeners, local_ip, &forbidden)
                    }) {
                        let auth_rev = net_snap.port_map_auth_rev;
                        let net_epoch = net_snap.network_epoch;
                        let outcome = crate::secure_room::runtime().block_on(
                            reconcile_port_mapping_step(
                                existing_map.as_ref(),
                                || async {
                                    if let Some(prev) = existing_map.as_ref() {
                                        crate::net::port_map::renew_port_mapping(
                                            true,
                                            prev,
                                            crate::net::port_map::DEFAULT_LEASE_SECS,
                                            &forbidden,
                                        )
                                        .await
                                    } else {
                                        crate::net::port_map::acquire_verified_port_mapping(
                                            true,
                                            gw_ip,
                                            &verified_ep,
                                            crate::net::port_map::DEFAULT_LEASE_SECS,
                                            &forbidden,
                                        )
                                        .await
                                    }
                                },
                                || {
                                    let cur = crate::net::snapshot();
                                    sampled_alive.load(AtomicOrdering::SeqCst)
                                        && cur.port_map_authorized
                                        && cur.port_map_auth_rev == auth_rev
                                        && cur.network_epoch == net_epoch
                                },
                                |url| add_mapped_listener_rpc(&sample_cli, rpc, url),
                                |url| remove_mapped_listener_rpc(&sample_cli, rpc, url),
                                |m| async move { release_with_retry(&m, 2).await },
                            ),
                        );
                        match outcome {
                            PortMapStepOutcome::Registered {
                                mapping,
                                stage,
                                failed_release,
                            } => {
                                let url = mapping.external_url();
                                let proto = mapping.protocol;
                                if let Some(old_unreleased) = failed_release {
                                    pending_releases.push((old_unreleased, 3));
                                }
                                let mut holder = port_map_holder.lock();
                            if !sampled_alive.load(AtomicOrdering::SeqCst) {
                                drop(holder);
                                let _ = crate::secure_room::runtime().block_on(release_with_retry(&mapping, 2));
                                break;
                            }
                            *holder = Some(mapping);
                            drop(holder);
                                let _ = crate::net::update_port_map_stage_if_auth_rev(
                                    auth_rev, stage,
                                );
                                port_map_retry_after = None;
                                port_map_backoff_secs = 15;
                                logging!("PortMap", "Mapped transport port {} ({:?})", url, proto);
                            }
                            PortMapStepOutcome::RenewalFailedKeepOld { existing, error } => {
                                // Keep unexpired mappings on renewal failure so leave/revoke can still release them, then back off and retry
                                *port_map_holder.lock() = Some(existing);
                                let delay = port_map_backoff_secs;
                                port_map_retry_after =
                                    Some(Instant::now() + Duration::from_secs(delay));
                                port_map_backoff_secs =
                                    (port_map_backoff_secs.saturating_mul(2)).min(300);
                                logging!(
                                    "PortMap",
                                    "Port mapping renewal failed; retrying within the current lease in {}s: {}",
                                    delay,
                                    error
                                );
                            }
                            PortMapStepOutcome::Cancelled { failed_release } => {
                                if let Some(unreleased) = failed_release {
                                    pending_releases.push((unreleased, 3));
                                }
                                if !crate::net::snapshot().port_map_authorized {
                                    port_map_holder.lock().take();
                                    crate::net::update_port_map_stage(
                                        crate::net::port_map::MappingStage::Idle,
                                    );
                                }
                            }
                            PortMapStepOutcome::Failed {
                                error,
                                failed_release,
                            } => {
                                if let Some(unreleased) = failed_release {
                                    pending_releases.push((unreleased, 3));
                                }
                                port_map_holder.lock().take();
                                let _ = crate::net::update_port_map_stage_if_auth_rev(
                                    auth_rev,
                                    crate::net::port_map::MappingStage::Failed(error.clone()),
                                );
                                let delay = port_map_backoff_secs;
                                port_map_retry_after =
                                    Some(Instant::now() + Duration::from_secs(delay));
                                port_map_backoff_secs =
                                    (port_map_backoff_secs.saturating_mul(2)).min(300);
                                logging!(
                                    "PortMap",
                                    "Port mapping failed; retrying in {}s: {}",
                                    delay,
                                    error
                                );
                            }
                        }
                    }
                }
            }

            // Evaluate external reachability strictly: without an external port probe service,
            // STUN public IP observations keep `port_probe_confirmed = false` and stay in `RouterAccepted`
            if let Some(active_map) = port_map_holder.lock().clone() {
                let cur_snap = crate::net::snapshot();
                let mut stage = cur_snap.port_map_stage.clone();
                if let Some(proof) =
                    evaluate_public_reachability_proof(node_info.as_ref(), &active_map, false)
                {
                    stage = stage.promote_public_reachable(proof);
                }
                if matches!(stage, crate::net::port_map::MappingStage::PublicReachable(_)) {
                    let announced = node_info.as_ref().is_some_and(|info| {
                        info.mapped_listeners
                            .iter()
                            .any(|u| u.eq_ignore_ascii_case(&active_map.external_url()))
                    });
                    if let Some(corr) = correlate_authenticated_mapped_peer(
                        &peers,
                        e2e_status.as_ref(),
                        &active_map,
                        announced,
                        true,
                    ) {
                        stage = stage.promote_peer_authenticated(&corr);
                    }
                }
                if stage != cur_snap.port_map_stage {
                    let _ = crate::net::update_port_map_stage_if_auth_rev(
                        cur_snap.port_map_auth_rev,
                        stage,
                    );
                }
            }
        }
    }
}

fn add_mapped_listener_rpc(cli: &Path, rpc: u16, url: &str) -> bool {
    start_cli(cli)
        .stdout(Stdio::null())
        .args(["-p", &format!("127.0.0.1:{rpc}"), "mapped-listener", "add", url])
        .status()
        .is_ok_and(|s| s.success())
}

fn remove_mapped_listener_rpc(cli: &Path, rpc: u16, url: &str) -> bool {
    start_cli(cli)
        .stdout(Stdio::null())
        .args(["-p", &format!("127.0.0.1:{rpc}"), "mapped-listener", "remove", url])
        .status()
        .is_ok_and(|s| s.success())
}

pub fn apply_egress_policy_rpc(
    cli: &Path,
    rpc: u16,
    room_network: &str,
    interface_name: Option<&str>,
) -> Result<Value, String> {
    let iface_arg = interface_name.map(str::trim).unwrap_or("");
    let args = [
        "-o",
        "json",
        "egress",
        "set",
        "--room",
        room_network,
        "--interface",
        iface_arg,
    ];
    let (ok, payload) = query_cli_json_detailed(cli, rpc, &args, 2500)
        .map_err(|e| format!("更新运行中内核出口策略超时或失败: {e:?}"))?;
    let val = payload.ok_or_else(|| "运行中内核未返回出口更新结果".to_string())?;
    let applied = val.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    if !ok || !applied {
        let msg = val
            .get("error")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("运行中内核拒绝了该出口网卡");
        return Err(msg.to_string());
    }
    Ok(val)
}

#[derive(Debug, PartialEq, Eq)]
enum PortMapStepOutcome {
    Registered {
        mapping: crate::net::port_map::ActiveMapping,
        stage: crate::net::port_map::MappingStage,
        failed_release: Option<crate::net::port_map::ActiveMapping>,
    },
    RenewalFailedKeepOld {
        existing: crate::net::port_map::ActiveMapping,
        error: String,
    },
    Cancelled {
        failed_release: Option<crate::net::port_map::ActiveMapping>,
    },
    Failed {
        error: String,
        failed_release: Option<crate::net::port_map::ActiveMapping>,
    },
}

async fn release_with_retry(
    mapping: &crate::net::port_map::ActiveMapping,
    max_attempts: u8,
) -> Result<(), String> {
    let attempts = max_attempts.clamp(1, 4);
    let mut last_err = String::new();
    for i in 0..attempts {
        match crate::net::port_map::release_port_mapping(mapping).await {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = err;
                if i + 1 < attempts {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }
    Err(last_err)
}

fn mapping_replaced_in_place(
    old: &crate::net::port_map::ActiveMapping,
    new: &crate::net::port_map::ActiveMapping,
) -> bool {
    old.protocol == new.protocol
        && old.gateway == new.gateway
        && old.local_ip == new.local_ip
        && old.internal_port == new.internal_port
        && old.transport == new.transport
}

async fn reconcile_port_mapping_step<FAcq, FutAcq, FValid, FAdd, FRem, FRel, FutRel>(
    existing: Option<&crate::net::port_map::ActiveMapping>,
    acquire: FAcq,
    still_valid: FValid,
    mut add_listener: FAdd,
    mut remove_listener: FRem,
    release: FRel,
) -> PortMapStepOutcome
where
    FAcq: FnOnce() -> FutAcq,
    FutAcq: std::future::Future<Output = Result<crate::net::port_map::MappingStage, String>>,
    FValid: Fn() -> bool,
    FAdd: FnMut(&str) -> bool,
    FRem: FnMut(&str) -> bool,
    FRel: Fn(crate::net::port_map::ActiveMapping) -> FutRel,
    FutRel: std::future::Future<Output = Result<(), String>>,
{
    if !still_valid() {
        return PortMapStepOutcome::Cancelled {
            failed_release: None,
        };
    }
    let stage = match acquire().await {
        Ok(s) => s,
        Err(err) => {
            if let Some(prev) = existing {
                if !prev.is_expired() {
                    return PortMapStepOutcome::RenewalFailedKeepOld {
                        existing: prev.clone(),
                        error: err,
                    };
                }
                let _ = remove_listener(&prev.external_url());
            }
            return PortMapStepOutcome::Failed {
                error: err,
                failed_release: None,
            };
        }
    };
    let Some(new_map) = stage.active_mapping().cloned() else {
        if let Some(prev) = existing.filter(|m| !m.is_expired()) {
            return PortMapStepOutcome::RenewalFailedKeepOld {
                existing: prev.clone(),
                error: "路由器未返回有效端口映射".into(),
            };
        }
        return PortMapStepOutcome::Failed {
            error: "路由器未返回有效端口映射".into(),
            failed_release: None,
        };
    };

    // Re-check authorization, session liveness, and network generation after async I/O
    if !still_valid() {
        let failed_release = if release(new_map.clone()).await.is_err() {
            Some(new_map)
        } else {
            None
        };
        return PortMapStepOutcome::Cancelled { failed_release };
    }

    let new_url = new_map.external_url();
    let old_url = existing.map(|m| m.external_url());
    let mut old_failed_release = None;

    if old_url.as_deref() != Some(new_url.as_str()) {
        // Register the new listener first so an unexpired mapping survives registration failure
        if !add_listener(&new_url) {
            let new_is_same_slot = existing.is_some_and(|prev| mapping_replaced_in_place(prev, &new_map));
            let failed_release = if !new_is_same_slot && release(new_map.clone()).await.is_err() {
                Some(new_map)
            } else {
                None
            };
            if let Some(prev) = existing.filter(|m| !m.is_expired()) {
                return PortMapStepOutcome::RenewalFailedKeepOld {
                    existing: prev.clone(),
                    error: "EasyTier 注册新映射监听失败，保留旧映射".into(),
                };
            }
            return PortMapStepOutcome::Failed {
                error: "EasyTier 注册映射监听失败，已回滚路由器映射".into(),
                failed_release,
            };
        }
        if let Some(prev) = existing {
            let _ = remove_listener(&prev.external_url());
            // Never delete when the router renews or reassigns the same internal slot in place
            if !mapping_replaced_in_place(prev, &new_map)
                && release(prev.clone()).await.is_err()
            {
                old_failed_release = Some(prev.clone());
            }
        }
    }

    // Final check after registration in case auth was revoked during CLI RPC
    if !still_valid() {
        let _ = remove_listener(&new_url);
        let failed_release = if release(new_map.clone()).await.is_err() {
            Some(new_map)
        } else {
            None
        };
        return PortMapStepOutcome::Cancelled { failed_release };
    }

    PortMapStepOutcome::Registered {
        mapping: new_map,
        stage,
        failed_release: old_failed_release,
    }
}

struct CoreNodeInfo {
    listeners: Vec<String>,
    mapped_listeners: Vec<String>,
    stun_public_ip: Option<Ipv4Addr>,
}

fn query_core_node_info(cli: &Path, rpc: u16) -> Option<CoreNodeInfo> {
    let val = query_cli_json::<Value>(cli, rpc, &["-o", "json", "node"])?;
    let listeners = val
        .get("listeners")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let mapped_listeners = val
        .get("mapped_listeners")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let stun_public_ip = val
        .get("stun_info")
        .and_then(|s| s.get("public_ip"))
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str())
                .find_map(|s| s.parse::<Ipv4Addr>().ok())
        });
    Some(CoreNodeInfo {
        listeners,
        mapped_listeners,
        stun_public_ip,
    })
}

fn evaluate_public_reachability_proof(
    node_info: Option<&CoreNodeInfo>,
    mapping: &crate::net::port_map::ActiveMapping,
    external_port_probe_confirmed: bool,
) -> Option<crate::net::port_map::ExternalReachabilityProof> {
    let observed_public_ip = node_info.and_then(|info| info.stun_public_ip)?;
    Some(crate::net::port_map::ExternalReachabilityProof {
        observed_public_ip,
        observed_external_port: mapping.external_port,
        port_probe_confirmed: external_port_probe_confirmed,
    })
}

fn correlate_authenticated_mapped_peer(
    peers: &[PeerRoute],
    e2e_status: Option<&Value>,
    mapping: &crate::net::port_map::ActiveMapping,
    mapped_listener_announced: bool,
    external_reachability_verified: bool,
) -> Option<crate::net::port_map::PeerAuthCorrelation> {
    if !mapped_listener_announced
        || !external_reachability_verified
        || crate::net::port_map::is_private_or_cgnat(mapping.external_ip)
    {
        return None;
    }
    let authed_peers: std::collections::HashSet<u32> = e2e_status
        .and_then(|v| v.get("peers"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|p| p.get("has_active_session").and_then(|b| b.as_bool()) == Some(true))
                .filter_map(|p| p.get("peer_id").and_then(|id| id.as_u64()).map(|n| n as u32))
                .collect()
        })
        .unwrap_or_default();

    let expected_proto = mapping.transport.scheme();
    let expected_int_suffix = format!(":{}", mapping.internal_port);
    let expected_ext_suffix = format!(":{}", mapping.external_port);

    for peer in peers {
        let Some(route) = peer.route.as_ref() else {
            continue;
        };
        let Some(peer_id) = route.peer_id else {
            continue;
        };
        if !authed_peers.contains(&peer_id) || route.cost != 1 {
            continue;
        }
        let Some(conns) = peer.peer.as_ref().map(|p| &p.conns) else {
            continue;
        };
        for conn in conns {
            if conn.is_closed || conn.is_client || conn.conn_id.is_empty() {
                continue;
            }
            let Some(proto) = conn.protocol() else {
                continue;
            };
            if !proto.eq_ignore_ascii_case(expected_proto) {
                continue;
            }
            let Some(tunnel) = conn.tunnel.as_ref() else {
                continue;
            };
            let local_matches = tunnel.local_addr.ends_with(&expected_int_suffix)
                || tunnel.local_addr.ends_with(&expected_ext_suffix);
            let remote_non_lan = extract_ipv4_from_url(&tunnel.remote_addr)
                .is_some_and(|ip| !crate::net::port_map::is_private_or_cgnat(ip));
            if local_matches && remote_non_lan {
                return Some(crate::net::port_map::PeerAuthCorrelation {
                    peer_id,
                    conn_id: conn.conn_id.clone(),
                    e2e_authenticated: true,
                    is_direct_non_lan: true,
                    is_inbound_listener_conn: true,
                    mapped_listener_announced: true,
                    external_reachability_verified: true,
                    matched_mapped_port: true,
                    transport: mapping.transport,
                });
            }
        }
    }
    None
}

fn extract_ipv4_from_url(url: &str) -> Option<Ipv4Addr> {
    let after_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let host_port = after_scheme.split('/').next().unwrap_or(after_scheme);
    let host = host_port
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(host_port);
    host.parse::<Ipv4Addr>().ok()
}

fn select_verified_udp_endpoint(
    listeners: &[String],
    local_ip: Ipv4Addr,
    forbidden_ports: &[u16],
) -> Option<crate::net::port_map::VerifiedEasyTierEndpoint> {
    for s in listeners {
        if let Ok(ep) = crate::net::port_map::VerifiedEasyTierEndpoint::validate(
            s,
            local_ip,
            crate::net::port_map::TransportProto::Udp,
            forbidden_ports,
        ) {
            return Some(ep);
        }
    }
    None
}

fn switch_reason_text(reason: u32) -> &'static str {
    match reason {
        1 => "直连建立或恢复",
        2 => "原路径连续探测超时",
        3 => "备用路径持续更稳",
        4 => "初始路径选择",
        _ => "路径状态更新",
    }
}

fn launch_core(args: &[OsString], rpc: u16, room_network: &str) -> (Child, PathBuf) {
    let adaptive = std::env::var("TERRACOTTA_ADAPTIVE_PATHS")
        .map_or(true, |value| value == "1");
    let protect = std::env::var("TERRACOTTA_KCP_PROTECT")
        .map_or(true, |value| value == "1");
    let mut process = spawn_core(&FACTORY.exe, &FACTORY.dir, args, rpc, adaptive, protect, room_network)
        .expect("无法启动内嵌 EasyTier 联机内核");
    thread::sleep(Duration::from_millis(350));
    if matches!(process.try_wait(), Ok(None)) {
        logging!(
            "EasyTier",
            "Core started (adaptive routing: {}, KCP protection: {}, room relay off)",
            adaptive,
            protect
        );
        return (process, FACTORY.cli.clone());
    }
    if process.kill().is_ok() {
        let _ = process.wait();
    }
    panic!("联机内核启动异常退出");
}

fn spawn_core(
    exe: &Path,
    runtime_dir: &Path,
    args: &[OsString],
    rpc: u16,
    adaptive: bool,
    protect: bool,
    room_network: &str,
) -> std::io::Result<Child> {
    let prefs = get_relay_preferences();
    // New room sessions start unauthorized, global preferences supply only the rate cap
    let allow_relay = std::env::var("TERRACOTTA_RELAY_AUTH").as_deref() == Ok("1");
    let rate_mib_s = std::env::var("TERRACOTTA_RELAY_RATE_MBPS")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .map(clamp_rate_mib_s)
        .unwrap_or(prefs.rate_limit_mib_s);

    let secure_room = args.windows(2).any(|pair| pair[0] == "--hostname"
        && pair[1].to_str().is_some_and(|s| s.starts_with("terralink-room-") || s == "terralink-secure-guest"));
    let mut command = Command::new(exe);
    command
        .env_remove("ET_FILE_LOG_LEVEL")
        .env_remove("ET_FILE_LOG_DIR")
        .env("ET_TERRALINK_LOCAL_INGRESS_ONLY", if secure_room { "1" } else { "0" })
        .args(args)
        .args(["-r", &rpc.to_string()])
        .env("ET_TERRACOTTA_ADAPTIVE_PATHS", if adaptive { "1" } else { "0" })
        .env("ET_TERRACOTTA_KCP_PROTECT", if protect { "1" } else { "0" })
        .env("ET_TERRACOTTA_RELAY_AUTH", if allow_relay { "1" } else { "0" })
        .env("ET_TERRACOTTA_RELAY_ROOM", room_network)
        .env("ET_TERRACOTTA_RELAY_RATE_MBPS", format!("{rate_mib_s:.3}"))
        .current_dir(runtime_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // Persist local Ed25519 E2E identity and per-room peer trust tables under `%APPDATA%\Lanori\identity\`
    command
        .env("ET_TERRACOTTA_E2E_IDENTITY_FILE", APP_PATHS.identity.join("e2e-identity.key"))
        .env("ET_TERRACOTTA_E2E_TRUST_FILE", APP_PATHS.identity.join("e2e-trust.json"));

    if let Some(bind_iface) = crate::net::snapshot()
        .selection
        .and_then(|s| s.bind_interface_arg)
    {
        command.env("ET_TERRALINK_BIND_INTERFACE", &bind_iface);
        logging!("EasyTier", "Bound transport to {}", bind_iface);
    }

    #[cfg(target_family = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }

    #[cfg(target_os = "windows")]
    {
        let mut child = command.spawn()?;
        if let Err(error) = crate::win_native::bind_owned_core(&child) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        Ok(child)
    }
    #[cfg(not(target_os = "windows"))]
    command.spawn()
}

pub fn cleanup() {
    // Reuse verified core binaries under `%APPDATA%\Lanori\runtime\<ver>\` across restarts without re-extracting
    let _ = &*EASYTIER_DIR;
}

impl EasyTier {
    pub fn is_alive(&self) -> bool {
        matches!(self.process.lock().try_wait(), Ok(None))
    }

    pub fn telemetry_handle(&self) -> Arc<Mutex<NetworkTelemetry>> {
        self.telemetry.clone()
    }

    pub fn relay_auth_handle(&self) -> Arc<Mutex<RoomRelayAuth>> {
        self.relay_auth.clone()
    }

    pub fn relay_policy_coord_handle(&self) -> Arc<Mutex<()>> {
        self.relay_policy_coord.clone()
    }

    pub fn session_seq(&self) -> u64 {
        self.session_seq
    }

    pub fn session_alive_handle(&self) -> Arc<AtomicBool> {
        self.session_alive.clone()
    }

    pub fn room_id(&self) -> String {
        self.room_id.clone()
    }

    pub fn rpc_endpoint(&self) -> (PathBuf, u16, String) {
        (self.cli.clone(), self.rpc, self.room_network.clone())
    }

    pub fn get_players(&self) -> Option<Vec<EasyTierMember>> {
        let mut players: Vec<EasyTierMember> = vec![];
        for item in query_cli_json::<Vec<PeerRow>>(&self.cli, self.rpc, &["-o", "json", "peer"])? {
            let hostname = item.hostname;
            let address = item.ipv4.parse().ok();
            let is_local = item.cost == "Local";
            let nat = match item.nat_type.as_str() {
                "Unknown" => NatType::Unknown,
                "OpenInternet" => NatType::OpenInternet,
                "NoPat" => NatType::NoPAT,
                "FullCone" => NatType::FullCone,
                "Restricted" => NatType::Restricted,
                "PortRestricted" => NatType::PortRestricted,
                "Symmetric" => NatType::Symmetric,
                "SymUdpFirewall" => NatType::SymmetricUdpWall,
                "SymmetricEasyInc" => NatType::SymmetricEasyIncrease,
                "SymmetricEasyDec" => NatType::SymmetricEasyDecrease,
                _ => NatType::Unknown,
            };

            players.push(EasyTierMember { hostname, address, is_local, nat });
        }
        Some(players)
    }

    pub fn add_port_forward(&mut self, forwards: &[PortForward]) -> bool {
        let mut pending = forwards.to_vec();
        let rpc = format!("127.0.0.1:{}", self.rpc);
        for retry in 0..3 {
            let mut processes = Vec::with_capacity(pending.len());
            for forward in pending.drain(..) {
                let child = start_cli(&self.cli)
                    .stdout(Stdio::null())
                    .args([
                        "-p", &rpc, "port-forward", "add", forward.proto.name(),
                        &forward.local.to_string(), &forward.remote.to_string(),
                    ])
                    .spawn();
                processes.push((forward, child));
            }
            let deadline = Instant::now() + Duration::from_millis(1500);
            for (forward, child) in processes {
                let mut child = match child {
                    Ok(child) => child,
                    Err(error) => {
                        logging!("EasyTier CLI", @WARN "Could not launch port-forward command: {error}");
                        pending.push(forward);
                        continue;
                    }
                };
                let succeeded = loop {
                    match child.try_wait() {
                        Ok(Some(status)) => break status.success(),
                        Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
                        _ => {
                            if child.kill().is_ok() {
                                let _ = child.wait();
                            }
                            break false;
                        }
                    }
                };
                if !succeeded {
                    pending.push(forward);
                }
            }
            if pending.is_empty() {
                return true;
            }
            if retry < 2 {
                thread::sleep(Duration::from_millis(300 * (retry + 1)));
            }
        }
        logging!("EasyTier CLI", @WARN "Failed to apply {} port-forward rule(s)", pending.len());
        false
    }
}

#[derive(Debug, Clone)]
pub enum RelayRpcOutcome {
    Applied(Value),
    DefiniteError(String),
    Uncertain(String),
}

pub fn parse_core_relay_state(status: &Value, room: &str) -> Option<(bool, f64)> {
    let reported_room = status.get("room_name")?.as_str()?;
    if reported_room.is_empty() || reported_room != room {
        return None;
    }
    let authorized = status.get("authorized")?.as_bool()?;
    let bytes_per_second = status.get("rate_limit_bps")?.as_u64()?;
    let rate = bytes_per_second as f64 / (1024.0 * 1024.0);
    if (bytes_per_second == 0 && !authorized) || validate_rate_mib_s(rate).is_ok() {
        Some((authorized, rate))
    } else {
        None
    }
}

pub fn rate_matches(actual: f64, target: f64) -> bool {
    // Format CLI argument to 3 decimals, core truncates to whole bytes
    let as_bps = |rate: f64| (rate * (1024.0 * 1024.0)) as u64;
    let target = format!("{target:.3}").parse::<f64>().expect("formatted relay rate");
    as_bps(actual) == as_bps(target)
}

pub fn apply_relay_policy_rpc_detailed(
    cli: &Path,
    rpc: u16,
    room_network: &str,
    allow: bool,
    rate_mib_s: f64,
) -> RelayRpcOutcome {
    let allow_str = if allow { "true" } else { "false" };
    let rate_str = format!("{rate_mib_s:.3}");
    let args = [
        "relay",
        "set",
        "--allow",
        allow_str,
        "--room",
        room_network,
        "--rate-mib-s",
        &rate_str,
    ];
    match query_cli_json_detailed(cli, rpc, &args, 4500) {
        Ok((true, Some(resp)))
            if parse_core_relay_state(&resp, room_network)
                .is_some_and(|(enabled, rate)| enabled == allow && rate_matches(rate, rate_mib_s)) =>
        {
            logging!(
                "Relay",
                "Room relay {} (limit {:.0} KiB/s)",
                if allow { "enabled" } else { "disabled" },
                rate_mib_s * 1024.0
            );
            RelayRpcOutcome::Applied(resp)
        }
        Ok((true, _)) => RelayRpcOutcome::Uncertain("内核响应不完整或与请求策略不一致".into()),
        Ok((false, _)) => RelayRpcOutcome::Uncertain("内核 CLI 返回非零退出码，需核对策略状态".into()),
        Err(LiveQueryError::Timeout) => {
            RelayRpcOutcome::Uncertain("等待内核中继策略响应超时".into())
        }
        Err(LiveQueryError::InvalidJson) => {
            RelayRpcOutcome::Uncertain("内核响应格式无效或中途截断".into())
        }
        Err(LiveQueryError::StartFailed(reason)) => {
            RelayRpcOutcome::DefiniteError(format!("未能启动内核 CLI: {reason}"))
        }
        Err(LiveQueryError::CliFailed(reason)) => {
            RelayRpcOutcome::Uncertain(format!("调用内核 CLI 异常: {reason}"))
        }
    }
}

pub fn apply_relay_policy_rpc(
    cli: &Path,
    rpc: u16,
    room_network: &str,
    allow: bool,
    rate_mib_s: f64,
) -> Option<Value> {
    match apply_relay_policy_rpc_detailed(cli, rpc, room_network, allow, rate_mib_s) {
        RelayRpcOutcome::Applied(v) => Some(v),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub enum LiveQueryError {
    StartFailed(String),
    CliFailed(String),
    Timeout,
    InvalidJson,
}

pub fn query_relay_status_live_strict(cli: &Path, rpc: u16, room: &str) -> Result<Value, LiveQueryError> {
    match query_cli_json_detailed(cli, rpc, &["relay", "status"], 3500) {
        Ok((true, Some(v))) if parse_core_relay_state(&v, room).is_some() => Ok(v),
        Ok((true, _)) => Err(LiveQueryError::InvalidJson),
        Ok((false, _)) => Err(LiveQueryError::CliFailed("内核 CLI 返回非零退出码".into())),
        Err(err) => Err(err),
    }
}

pub fn query_e2e_status_live_strict(cli: &Path, rpc: u16) -> Result<Value, LiveQueryError> {
    match query_cli_json_detailed(cli, rpc, &["e2e", "status"], 3500) {
        Ok((true, Some(v))) if v.is_object() => Ok(v),
        Ok((true, _)) => Err(LiveQueryError::InvalidJson),
        Ok((false, _)) => Err(LiveQueryError::CliFailed("内核 CLI 返回非零退出码".into())),
        Err(err) => Err(err),
    }
}

pub fn reset_e2e_trust_rpc(
    cli: &Path,
    rpc: u16,
    peer_id: Option<u32>,
    endpoint: Option<&str>,
    clear_room: bool,
) -> Result<Value, (u16, String, String)> {
    let mut args: Vec<String> = vec!["e2e".into(), "reset-trust".into()];
    if let Some(pid) = peer_id {
        args.push("--peer-id".into());
        args.push(pid.to_string());
    }
    if let Some(ep) = endpoint.filter(|s| !s.is_empty()) {
        args.push("--endpoint".into());
        args.push(ep.to_string());
    }
    if clear_room {
        args.push("--clear-room".into());
    }
    let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    match query_cli_json_detailed(cli, rpc, &refs, 4500) {
        Ok((exit_ok, Some(resp))) => {
            let rpc_ok = resp.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let persisted = resp.get("persisted").and_then(|v| v.as_bool()).unwrap_or(false);
            let status_str = resp
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or(if exit_ok && rpc_ok { "ok" } else { "reset_failed" })
                .to_string();
            let err_str = resp
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if exit_ok && rpc_ok && persisted {
                logging!("E2E", "Reset peer trust at user request ({})", status_str);
                Ok(resp)
            } else {
                let code = match status_str.as_str() {
                    "invalid_argument" => 400,
                    "trust_store_corrupted" | "trust_store_unreadable" => 409,
                    _ => 500,
                };
                let msg = if !err_str.is_empty() {
                    err_str
                } else if !persisted {
                    "E2E 信任重置持久化失败，已保留原信任状态".to_string()
                } else {
                    "内核拒绝或未能完成 E2E 信任重置".to_string()
                };
                logging!("E2E", "Peer trust reset failed [{}]: {}", status_str, msg);
                Err((code, status_str, msg))
            }
        }
        Ok((_, None)) => Err((
            502,
            "invalid_cli_response".to_string(),
            "内核 CLI 未返回有效的信任重置结果".to_string(),
        )),
        Err(LiveQueryError::Timeout) => Err((
            504,
            "cli_timeout".to_string(),
            "等待内核执行 E2E 信任重置超时".to_string(),
        )),
        Err(LiveQueryError::InvalidJson) => Err((
            502,
            "invalid_cli_response".to_string(),
            "内核返回的信任重置 JSON 格式无效".to_string(),
        )),
        Err(LiveQueryError::StartFailed(reason) | LiveQueryError::CliFailed(reason)) => Err((
            502,
            "cli_failed".to_string(),
            format!("调用内核重置信任失败: {reason}"),
        )),
    }
}

fn start_cli(exe: &Path) -> Command {
    let mut command = Command::new(exe);
    command
        .current_dir(&*EASYTIER_DIR)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command
}

#[derive(Deserialize)]
struct PeerRow {
    hostname: String,
    ipv4: String,
    cost: String,
    nat_type: String,
}

#[derive(Deserialize)]
struct PeerRoute {
    route: Option<Route>,
    peer: Option<PeerConnections>,
}

#[derive(Deserialize)]
struct Route {
    peer_id: Option<u32>,
    cost: i32,
    next_hop_peer_id: Option<u32>,
    cost_latency_first: Option<i32>,
    next_hop_peer_id_latency_first: Option<u32>,
    path_latency: Option<i32>,
    path_latency_latency_first: Option<i32>,
    ipv4_addr: Option<Ipv4Network>,
}

#[derive(Deserialize)]
struct Ipv4Network {
    address: Option<Ipv4Address>,
}

#[derive(Deserialize)]
struct Ipv4Address {
    addr: u32,
}

#[derive(Deserialize)]
struct PeerConnections {
    conns: Vec<PeerConnection>,
}

#[derive(Deserialize)]
struct PeerConnection {
    conn_id: String,
    #[serde(default)]
    is_client: bool,
    path_change_reason: Option<u32>,
    is_closed: bool,
    loss_rate: f64,
    stats: Option<ConnectionStats>,
    tunnel: Option<Tunnel>,
}

#[derive(Deserialize)]
struct ConnectionStats {
    latency_us: u64,
    jitter_us: Option<u64>,
    queued_packets: Option<u32>,
}

#[derive(Deserialize)]
struct Tunnel {
    tunnel_type: String,
    #[serde(default)]
    local_addr: String,
    #[serde(default)]
    remote_addr: String,
}

fn resolve_relays(peers: &[PeerRoute]) -> Vec<RelayRouteSnapshot> {
    let mut ip_by_peer_id: HashMap<u32, Ipv4Addr> = HashMap::new();
    for entry in peers {
        if let Some(route) = entry.route.as_ref() {
            if let (Some(pid), Some(ip)) = (
                route.peer_id,
                route
                    .ipv4_addr
                    .as_ref()
                    .and_then(|n| n.address.as_ref())
                    .map(|a| Ipv4Addr::from(a.addr)),
            ) {
                ip_by_peer_id.insert(pid, ip);
            }
        }
    }

    let mut out = Vec::new();
    for entry in peers {
        let Some(route) = entry.route.as_ref() else {
            continue;
        };
        let effective_cost = route
            .cost_latency_first
            .filter(|&c| c > 0)
            .unwrap_or(route.cost);
        if effective_cost <= 1 {
            continue;
        }
        let Some(target_ip) = route
            .ipv4_addr
            .as_ref()
            .and_then(|n| n.address.as_ref())
            .map(|a| Ipv4Addr::from(a.addr))
        else {
            continue;
        };
        let next_hop_peer_id = route
            .next_hop_peer_id_latency_first
            .filter(|&id| id != 0)
            .or_else(|| route.next_hop_peer_id.filter(|&id| id != 0));
        // Never report the target player's own IP as a relay node
        let relay_ip = next_hop_peer_id
            .and_then(|id| ip_by_peer_id.get(&id).copied())
            .filter(|&ip| ip != target_ip);
        let path_latency_ms = route
            .path_latency_latency_first
            .or(route.path_latency)
            .filter(|&ms| ms > 0);
        let display = match relay_ip {
            Some(relay) => format!("目标 {target_ip} 经中继 {relay} ({effective_cost}跳)"),
            None => format!("目标 {target_ip} 经玩家中继 ({effective_cost}跳)"),
        };
        out.push(RelayRouteSnapshot {
            target_ip: target_ip.to_string(),
            next_hop_peer_id,
            relay_ip: relay_ip.map(|ip| ip.to_string()),
            cost: effective_cost,
            path_latency_ms,
            display,
        });
    }
    out
}

impl PeerRoute {
    fn room_link_snapshots(&self) -> impl Iterator<Item = DirectLinkSnapshot> + '_ {
        self.room_address()
            .zip(self.peer.as_ref())
            .into_iter()
            .flat_map(|(address, peer)| {
                peer.conns.iter().filter_map(move |connection| connection.link_snapshot(address))
            })
    }

    fn active_path(&self) -> Option<(Ipv4Addr, &PeerConnection, u32)> {
        let address = self.room_address()?;
        self.peer.as_ref()?.conns.iter().find_map(|conn| {
            if conn.is_closed || conn.protocol().is_none() {
                return None;
            }
            conn.path_change_reason.map(|reason| (address, conn, reason))
        })
    }

    fn room_address(&self) -> Option<Ipv4Addr> {
        let route = self.route.as_ref()?;
        let address = Ipv4Addr::from(route.ipv4_addr.as_ref()?.address.as_ref()?.addr);
        (route.cost == 1 && address.octets()[..3] == [10, 144, 144]).then_some(address)
    }
}

impl PeerConnection {
    fn protocol(&self) -> Option<&str> {
        let name = self.tunnel.as_ref()?.tunnel_type.as_str();
        (!name.is_empty()
            && name.len() <= 12
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
        .then_some(name)
    }

    fn link_snapshot(&self, address: Ipv4Addr) -> Option<DirectLinkSnapshot> {
        if self.is_closed {
            return None;
        }
        let protocol = self.protocol()?.to_string();
        let measured_stats = self.stats.as_ref().filter(|stats| stats.latency_us > 0);
        let rtt_ms = measured_stats.map(|s| (s.latency_us as f64 / 100.0).round() / 10.0);
        let probe_loss_pct = if measured_stats.is_some() && (0.0..=1.0).contains(&self.loss_rate) {
            Some((self.loss_rate * 1000.0).round() / 10.0)
        } else {
            None
        };
        let jitter_ms = measured_stats
            .and_then(|s| s.jitter_us)
            .map(|j| (j as f64 / 100.0).round() / 10.0);
        let queued_packets = measured_stats.and_then(|s| s.queued_packets);
        Some(DirectLinkSnapshot {
            target_ip: address.to_string(),
            protocol,
            rtt_ms,
            probe_loss_pct,
            jitter_ms,
            queued_packets,
            selected: self.path_change_reason.is_some(),
            switch_reason: self.path_change_reason.map(|r| switch_reason_text(r).to_string()),
        })
    }
}

fn query_cli_json_detailed(
    cli: &Path,
    rpc: u16,
    args: &[&str],
    timeout_ms: u64,
) -> Result<(bool, Option<Value>), LiveQueryError> {
    const MAX_OUTPUT: u64 = 256 * 1024;
    let local_rpc = format!("127.0.0.1:{rpc}");
    let mut child = start_cli(cli)
        .args(["-p", &local_rpc])
        .args(args)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| LiveQueryError::StartFailed(e.to_string()))?;
    let stdout = child.stdout.take().expect("peer CLI stdout is piped");
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.take(MAX_OUTPUT + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > MAX_OUTPUT {
            return None;
        }
        serde_json::from_slice::<Value>(&bytes).ok()
    });
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let parsed = reader.join().ok().flatten();
                return Ok((status.success(), parsed));
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            Ok(None) => {
                if child.kill().is_ok() {
                    let _ = child.wait();
                }
                return Err(LiveQueryError::Timeout);
            }
            Err(e) => {
                if child.kill().is_ok() {
                    let _ = child.wait();
                }
                return Err(LiveQueryError::CliFailed(e.to_string()));
            }
        }
    }
}

#[derive(Deserialize)]
struct CoreTelemetry {
    version: u8,
    peers: Vec<PeerRoute>,
    relay: Option<Value>,
    e2e: Option<Value>,
    traffic: Option<Value>,
}

fn query_core_telemetry(cli: &Path, rpc: u16) -> Option<CoreTelemetry> {
    let sample: CoreTelemetry = query_cli_json_bounded(cli, rpc, &["telemetry"], 512 * 1024)?;
    (sample.version == 1).then_some(sample)
}

fn query_cli_json<T: DeserializeOwned + Send + 'static>(
    cli: &Path,
    rpc: u16,
    args: &[&str],
) -> Option<T> {
    query_cli_json_bounded(cli, rpc, args, 256 * 1024)
}

fn query_cli_json_bounded<T: DeserializeOwned + Send + 'static>(
    cli: &Path,
    rpc: u16,
    args: &[&str],
    max_output: u64,
) -> Option<T> {
    let local_rpc = format!("127.0.0.1:{rpc}");
    let mut child = start_cli(cli)
        .args(["-p", &local_rpc])
        .args(args)
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take().expect("peer CLI stdout is piped");
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.take(max_output + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > max_output {
            return None;
        }
        serde_json::from_slice(&bytes).ok()
    });
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    reader.join().ok().flatten()
                } else {
                    None
                };
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            _ => {
                if child.kill().is_ok() {
                    let _ = child.wait();
                }
                return None;
            }
        }
    }
}

impl Drop for EasyTier {
    fn drop(&mut self) {
        // Retire the session before stopping the core; `Drop` runs under `AppState` lock and must not take the relay coordinator lock
        {
            let _telemetry = self.telemetry.lock();
            self.session_alive.store(false, AtomicOrdering::SeqCst);
        }
        if let Some(mapping) = self.active_port_mapping.lock().take() {
            let cli = self.cli.clone();
            let rpc = self.rpc;
            let url = mapping.external_url();
            // Bound teardown to 2 seconds so exit neither blocks the UI nor leaks background tasks
            let _ = thread::spawn(move || {
                let _ = remove_mapped_listener_rpc(&cli, rpc, &url);
                let _ = crate::secure_room::runtime().block_on(async {
                    tokio::time::timeout(
                        Duration::from_secs(2),
                        release_with_retry(&mapping, 2),
                    )
                    .await
                });
                crate::net::update_port_map_stage(crate::net::port_map::MappingStage::Idle);
            });
        }
        logging!("EasyTier", "Killing EasyTier.");
        let mut process = self.process.lock();
        if process.kill().is_ok() {
            let _ = process.wait();
        } else if matches!(process.try_wait(), Ok(None)) {
            // Keep revocation attempts if termination fails, without blocking under `AppState` lock
            drop(process);
            let cli = self.cli.clone();
            let room = self.room_network.clone();
            let rpc = self.rpc;
            let rate = self.relay_auth.lock().rate_limit_mib_s;
            let process = self.process.clone();
            thread::spawn(move || {
                if !matches!(process.lock().try_wait(), Ok(None)) {
                    return;
                }
                let _ = apply_relay_policy_rpc(&cli, rpc, &room, false, rate);
                let mut process = process.lock();
                if process.kill().is_ok() {
                    let _ = process.wait();
                }
            });
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
pub(crate) fn test_relay_session(room: &str) -> (EasyTier, Arc<Mutex<Child>>) {
    use std::os::windows::process::CommandExt;
    let child = Command::new("ping.exe")
        .args(["-n", "30", "127.0.0.1"])
        .creation_flags(0x08000000)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let process = Arc::new(Mutex::new(child));
    let room_id = compute_room_id(room, "test-fixture");
    let session = EasyTier {
        process: process.clone(),
        rpc: 0,
        cli: PathBuf::new(),
        session_seq: NEXT_SESSION_SEQ.fetch_add(1, AtomicOrdering::SeqCst),
        session_alive: Arc::new(AtomicBool::new(true)),
        room_id: room_id.clone(),
        room_network: room.into(),
        relay_policy_coord: Arc::new(Mutex::new(())),
        relay_auth: Arc::new(Mutex::new(RoomRelayAuth::new_default_denied(room_id, 4.0))),
        telemetry: Arc::new(Mutex::new(NetworkTelemetry::default())),
        active_port_mapping: Arc::new(Mutex::new(None)),
    };
    (session, process)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use super::*;

    fn route_entry(peer_id: u32, ip: Ipv4Addr, cost: i32, next_hop: Option<u32>) -> PeerRoute {
        PeerRoute {
            route: Some(Route {
                peer_id: Some(peer_id),
                cost,
                next_hop_peer_id: next_hop,
                cost_latency_first: None,
                next_hop_peer_id_latency_first: None,
                path_latency: Some(25),
                path_latency_latency_first: None,
                ipv4_addr: Some(Ipv4Network {
                    address: Some(Ipv4Address { addr: u32::from(ip) }),
                }),
            }),
            peer: None,
        }
    }

    #[test]
    fn resolve_relays_distinguishes_target_and_actual_relay_node() {
        let peers = vec![
            route_entry(10, Ipv4Addr::new(10, 144, 144, 1), 2, Some(30)),
            route_entry(30, Ipv4Addr::new(10, 144, 144, 3), 1, Some(30)),
        ];
        let relays = resolve_relays(&peers);
        assert_eq!(relays.len(), 1);
        assert_eq!(relays[0].target_ip, "10.144.144.1");
        assert_eq!(relays[0].relay_ip.as_deref(), Some("10.144.144.3"));
        assert_eq!(relays[0].next_hop_peer_id, Some(30));
        assert_eq!(relays[0].cost, 2);
        assert!(relays[0].display.contains("目标 10.144.144.1"));
        assert!(relays[0].display.contains("经中继 10.144.144.3"));
    }

    #[test]
    fn resolve_relays_never_disguises_target_ip_when_next_hop_unknown() {
        let peers = vec![
            route_entry(10, Ipv4Addr::new(10, 144, 144, 1), 2, Some(999)),
        ];
        let relays = resolve_relays(&peers);
        assert_eq!(relays.len(), 1);
        assert_eq!(relays[0].target_ip, "10.144.144.1");
        assert_eq!(relays[0].relay_ip, None);
        assert_eq!(relays[0].display, "目标 10.144.144.1 经玩家中继 (2跳)");
    }

    #[test]
    fn sha256_matches_fips_vector() {
        // Empty input vector
        assert_eq!(
            hex::encode(sha256_bytes(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // Standard "abc" vector
        assert_eq!(
            hex::encode(sha256_bytes(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // NIST 448-bit (56-byte) padding boundary vector
        assert_eq!(
            hex::encode(sha256_bytes(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // NIST 896-bit (112-byte) multi-block vector
        assert_eq!(
            hex::encode(sha256_bytes(
                b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
            )),
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
        );
    }

    #[test]
    fn relay_rate_validation_and_save_failure_preserve_file() {
        assert!(validate_rate_mib_s(f64::NAN).is_err());
        assert!(validate_rate_mib_s(f64::INFINITY).is_err());
        assert!(validate_rate_mib_s(0.0).is_err());
        assert!(validate_rate_mib_s(0.05).is_err());
        assert!(validate_rate_mib_s(64.0).is_err());
        assert_eq!(validate_rate_mib_s(2.5).unwrap(), 2.5);

        let dir = std::env::temp_dir().join(format!("tc-prefs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let blocked = crate::paths::AppPaths::from_root(dir.join("blocked-db")).unwrap();
        fs::create_dir(blocked.config.join("terralink.db")).unwrap();
        let prefs = RelayPreferences { version: 2, rate_limit_mib_s: 3.0 };
        assert!(crate::storage::save_relay_rate(&blocked, prefs.rate_limit_mib_s).is_err());
        let paths = crate::paths::AppPaths::from_root(dir.clone()).unwrap();
        crate::storage::initialize(&paths).unwrap();
        crate::storage::save_relay_rate(&paths, prefs.rate_limit_mib_s).unwrap();
        assert_eq!(crate::storage::relay_rate(&paths), 3.0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn room_id_isolates_same_name_with_different_secret_and_hides_secret() {
        let id_a = compute_room_id("shared-display-room", "secret-alpha");
        let id_b = compute_room_id("shared-display-room", "secret-beta");
        assert_eq!(id_a.len(), 64);
        assert_ne!(id_a, id_b);
        assert!(!id_a.contains("secret-alpha"));
        assert!(!id_a.contains("shared-display-room"));
    }

    #[test]
    fn legacy_relay_settings_migration_preserves_rate_without_granting_relay() {
        let legacy = r#"{"consented":true,"allow_relay":true,"rate_limit_mib_s":2.5}"#;
        let migrated = crate::storage::parse_relay(legacy.as_bytes()).unwrap();
        assert!((migrated - 2.5).abs() < 1e-6);

        let room_b = RoomRelayAuth::new_default_denied(
            compute_room_id("room-b", "sec-b"),
            migrated,
        );
        assert!(!room_b.consented);
        assert!(!room_b.allow_relay);
    }

    #[test]
    fn room_relay_auth_isolation_blocks_room_b_after_room_a_consent() {
        let id_a = compute_room_id("room-same-name", "sec-a");
        let id_b = compute_room_id("room-same-name", "sec-b");

        let mut auth_a = RoomRelayAuth::new_default_denied(id_a.clone(), 4.0);
        // Room A requires explicit confirmation first
        assert!(auth_a.apply_room_decision(&id_a, Some(true), None, false).is_err());
        assert!(!auth_a.allow_relay);
        // Room A auth takes effect after confirmation
        let st_a = auth_a.apply_room_decision(&id_a, Some(true), Some(2.0), true).unwrap();
        assert!(st_a.consented && st_a.allow_relay);
        // Room A stops relaying after revocation
        let st_a2 = auth_a.apply_room_decision(&id_a, Some(false), None, false).unwrap();
        assert!(!st_a2.allow_relay);

        // Room B starts fresh and cannot inherit room A's ID or confirmation
        let mut auth_b = RoomRelayAuth::new_default_denied(id_b.clone(), 2.0);
        assert!(!auth_b.consented && !auth_b.allow_relay);
        assert!(auth_b.apply_room_decision(&id_a, Some(true), None, true).is_err());
        assert!(auth_b.apply_room_decision(&id_b, Some(true), None, false).is_err());
        assert!(!auth_b.allow_relay);
        let st_b = auth_b.apply_room_decision(&id_b, Some(true), None, true).unwrap();
        assert!(st_b.consented && st_b.allow_relay);
    }

    fn sample_mapping(ext_port: u16) -> crate::net::port_map::ActiveMapping {
        crate::net::port_map::ActiveMapping {
            protocol: crate::net::port_map::MappingProtocol::Pcp,
            transport: crate::net::port_map::TransportProto::Udp,
            gateway: Ipv4Addr::new(192, 168, 1, 1),
            gateway_port: 5351,
            local_ip: Ipv4Addr::new(192, 168, 1, 10),
            internal_port: 11010,
            external_ip: Ipv4Addr::new(203, 0, 113, 42),
            external_port: ext_port,
            lease_secs: 1800,
            acquired_at: Instant::now(),
            pcp_nonce: Some([5u8; 12]),
            upnp_control: None,
        }
    }

    #[test]
    fn port_map_revocation_and_exit_mid_flight_roll_back_without_registering() {
        let rt = crate::secure_room::runtime();
        let valid = Arc::new(AtomicBool::new(true));
        let added = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let released = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let valid_c = valid.clone();
        let added_c = added.clone();
        let released_c = released.clone();
        let outcome = rt.block_on(reconcile_port_mapping_step(
            None,
            || {
                let valid_inner = valid_c.clone();
                async move {
                    // Simulate user revoke or room leave while router RPC is in flight
                    valid_inner.store(false, AtomicOrdering::SeqCst);
                    Ok(crate::net::port_map::MappingStage::RouterAccepted(sample_mapping(11010)))
                }
            },
            || valid.load(AtomicOrdering::SeqCst),
            |_| {
                added_c.fetch_add(1, AtomicOrdering::SeqCst);
                true
            },
            |_| true,
            move |_| {
                let rel = released_c.clone();
                async move {
                    rel.fetch_add(1, AtomicOrdering::SeqCst);
                    Ok(())
                }
            },
        ));
        assert_eq!(outcome, PortMapStepOutcome::Cancelled { failed_release: None });
        assert_eq!(added.load(AtomicOrdering::SeqCst), 0, "revoked mapping must never register listener");
        assert_eq!(released.load(AtomicOrdering::SeqCst), 1, "in-flight mapping must roll back on cancel");
    }

    #[test]
    fn port_map_rpc_registration_failure_rolls_back_and_enters_failed() {
        let rt = crate::secure_room::runtime();
        let released = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let released_c = released.clone();
        let outcome = rt.block_on(reconcile_port_mapping_step(
            None,
            || async {
                Ok(crate::net::port_map::MappingStage::RouterAccepted(sample_mapping(11010)))
            },
            || true,
            |_| false,
            |_| true,
            move |_| {
                let rel = released_c.clone();
                async move {
                    rel.fetch_add(1, AtomicOrdering::SeqCst);
                    Ok(())
                }
            },
        ));
        assert!(matches!(outcome, PortMapStepOutcome::Failed { .. }));
        assert_eq!(released.load(AtomicOrdering::SeqCst), 1, "failed RPC must roll back router mapping");
    }

    #[test]
    fn port_map_renewal_failure_preserves_unexpired_old_mapping_and_same_endpoint_never_deletes() {
        let rt = crate::secure_room::runtime();
        let old = sample_mapping(11010);
        let removed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let released = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // Keep unexpired mapping record when renewal fails
        let rem_c = removed.clone();
        let rel_c = released.clone();
        let out_fail = rt.block_on(reconcile_port_mapping_step(
            Some(&old),
            || async { Err("router busy".to_string()) },
            || true,
            |_| true,
            |_| {
                rem_c.fetch_add(1, AtomicOrdering::SeqCst);
                true
            },
            move |_| {
                let rel = rel_c.clone();
                async move {
                    rel.fetch_add(1, AtomicOrdering::SeqCst);
                    Ok(())
                }
            },
        ));
        assert!(matches!(
            out_fail,
            PortMapStepOutcome::RenewalFailedKeepOld { ref existing, .. } if existing.external_port == 11010
        ));
        assert_eq!(removed.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(released.load(AtomicOrdering::SeqCst), 0);

        // Same-endpoint renewal must not drop the listener or delete the renewed mapping
        let added = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let add_c = added.clone();
        let rem_c2 = removed.clone();
        let rel_c2 = released.clone();
        let out_same = rt.block_on(reconcile_port_mapping_step(
            Some(&old),
            || async {
                Ok(crate::net::port_map::MappingStage::RouterAccepted(sample_mapping(11010)))
            },
            || true,
            |_| {
                add_c.fetch_add(1, AtomicOrdering::SeqCst);
                true
            },
            |_| {
                rem_c2.fetch_add(1, AtomicOrdering::SeqCst);
                true
            },
            move |_| {
                let rel = rel_c2.clone();
                async move {
                    rel.fetch_add(1, AtomicOrdering::SeqCst);
                    Ok(())
                }
            },
        ));
        assert!(matches!(out_same, PortMapStepOutcome::Registered { failed_release: None, .. }));
        assert_eq!(added.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(removed.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(released.load(AtomicOrdering::SeqCst), 0);
    }

    #[test]
    fn port_map_external_port_change_revokes_old_listener_and_keeps_old_if_add_fails() {
        let rt = crate::secure_room::runtime();
        let old = sample_mapping(11010);
        let removed_urls = Arc::new(Mutex::new(Vec::<String>::new()));
        let added_urls = Arc::new(Mutex::new(Vec::<String>::new()));
        let released = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rem_c = removed_urls.clone();
        let add_c = added_urls.clone();
        let rel_c = released.clone();

        // PCP in-place port change (shared internal slot): withdraw old announcement, register new listener, never send router delete
        let outcome = rt.block_on(reconcile_port_mapping_step(
            Some(&old),
            || async {
                Ok(crate::net::port_map::MappingStage::RouterAccepted(sample_mapping(42010)))
            },
            || true,
            |u| {
                add_c.lock().push(u.to_string());
                true
            },
            |u| {
                rem_c.lock().push(u.to_string());
                true
            },
            move |_| {
                let rel = rel_c.clone();
                async move {
                    rel.fetch_add(1, AtomicOrdering::SeqCst);
                    Ok(())
                }
            },
        ));
        assert!(matches!(outcome, PortMapStepOutcome::Registered { failed_release: None, .. }));
        assert_eq!(*removed_urls.lock(), vec!["udp://203.0.113.42:11010".to_string()]);
        assert_eq!(*added_urls.lock(), vec!["udp://203.0.113.42:42010".to_string()]);
        assert_eq!(released.load(AtomicOrdering::SeqCst), 0, "in-place PCP renewal must not delete shared slot");

        // Preserve the unexpired listener if registering the new port fails
        let rem_on_fail = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rem_f = rem_on_fail.clone();
        let out_add_fail = rt.block_on(reconcile_port_mapping_step(
            Some(&old),
            || async {
                Ok(crate::net::port_map::MappingStage::RouterAccepted(sample_mapping(43010)))
            },
            || true,
            |_| false,
            |_| {
                rem_f.fetch_add(1, AtomicOrdering::SeqCst);
                true
            },
            |_| async { Ok(()) },
        ));
        assert!(matches!(out_add_fail, PortMapStepOutcome::RenewalFailedKeepOld { .. }));
        assert_eq!(rem_on_fail.load(AtomicOrdering::SeqCst), 0);
    }

    #[test]
    fn port_map_release_retries_succeed_on_second_attempt_against_mock_pcp_gateway() {
        let rt = crate::secure_room::runtime();
        rt.block_on(async {
            let srv = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let port = srv.local_addr().unwrap().port();
            let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let att_c = attempts.clone();
            let task = tokio::spawn(async move {
                let mut buf = [0u8; 128];
                for idx in 0..2 {
                    let Ok((_, peer)) = srv.recv_from(&mut buf).await else { break };
                    att_c.fetch_add(1, AtomicOrdering::SeqCst);
                    let mut resp = [0u8; 60];
                    resp[0] = 2;
                    resp[1] = 0x80 | 1;
                    // First release returns NO_RESOURCES (4), retry returns SUCCESS (0)
                    resp[3] = if idx == 0 { 4 } else { 0 };
                    resp[24..36].copy_from_slice(&buf[24..36]);
                    let _ = srv.send_to(&resp, peer).await;
                }
            });

            let mut m = sample_mapping(11010);
            m.gateway = Ipv4Addr::LOCALHOST;
            m.gateway_port = port;
            m.local_ip = Ipv4Addr::LOCALHOST;
            release_with_retry(&m, 3).await.unwrap();
            task.await.unwrap();
            assert_eq!(attempts.load(AtomicOrdering::SeqCst), 2);
        });
    }

    #[test]
    fn peer_auth_correlation_rejects_lan_outbound_unannounced_and_unverified_connections() {
        let m = sample_mapping(11010);
        let mk_peer = |peer_id: u32, is_client: bool, local: &str, remote: &str| PeerRoute {
            route: Some(Route {
                peer_id: Some(peer_id),
                ipv4_addr: Some(Ipv4Network {
                    address: Some(Ipv4Address {
                        addr: u32::from(Ipv4Addr::new(10, 144, 144, 2)),
                    }),
                }),
                cost: 1,
                next_hop_peer_id: None,
                cost_latency_first: None,
                next_hop_peer_id_latency_first: None,
                path_latency: None,
                path_latency_latency_first: None,
            }),
            peer: Some(PeerConnections {
                conns: vec![PeerConnection {
                    conn_id: "c1".into(),
                    is_client,
                    path_change_reason: None,
                    is_closed: false,
                    loss_rate: 0.0,
                    tunnel: Some(Tunnel {
                        tunnel_type: "udp".into(),
                        local_addr: local.into(),
                        remote_addr: remote.into(),
                    }),
                    stats: None,
                }],
            }),
        };
        let e2e = serde_json::json!({
            "peers": [{ "peer_id": 99, "has_active_session": true }]
        });

        let lan_only = vec![mk_peer(99, false, "udp://192.168.1.10:11010", "udp://192.168.1.50:55555")];
        assert!(correlate_authenticated_mapped_peer(&lan_only, Some(&e2e), &m, true, true).is_none());

        let outbound_wan = vec![mk_peer(99, true, "udp://192.168.1.10:11010", "udp://198.51.100.88:55555")];
        assert!(correlate_authenticated_mapped_peer(&outbound_wan, Some(&e2e), &m, true, true).is_none());

        let inbound_wan = vec![mk_peer(99, false, "udp://192.168.1.10:11010", "udp://198.51.100.88:55555")];
        // Return `None` without external reachability proof, never bypass `RouterAccepted`
        assert!(correlate_authenticated_mapped_peer(&inbound_wan, Some(&e2e), &m, true, false).is_none());
        // Return `None` when the mapped listener is not announced
        assert!(correlate_authenticated_mapped_peer(&inbound_wan, Some(&e2e), &m, false, true).is_none());

        let unauth_e2e = serde_json::json!({
            "peers": [{ "peer_id": 99, "has_active_session": false }]
        });
        assert!(correlate_authenticated_mapped_peer(&inbound_wan, Some(&unauth_e2e), &m, true, true).is_none());

        // Promote only when inbound, non-LAN, E2E-authenticated, announced, and externally reachable
        let corr = correlate_authenticated_mapped_peer(&inbound_wan, Some(&e2e), &m, true, true).unwrap();
        assert_eq!(corr.peer_id, 99);
        assert_eq!(corr.conn_id, "c1");
        assert!(corr.is_inbound_listener_conn && corr.external_reachability_verified);
    }
}
