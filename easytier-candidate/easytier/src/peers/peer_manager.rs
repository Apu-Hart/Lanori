use std::{
    fmt::Debug,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{atomic::AtomicBool, Arc, Weak},
    time::{Instant, SystemTime},
};

use anyhow::Context;
use async_trait::async_trait;

use dashmap::{DashMap, DashSet};

use tokio::{
    sync::{
        mpsc::{self, UnboundedReceiver, UnboundedSender},
        Mutex, RwLock,
    },
    task::JoinSet,
};

use crate::{
    common::{
        compressor::{AdaptiveCompressOutcome, AdaptiveCompressor, Compressor as _, DefaultCompressor},
        constants::EASYTIER_VERSION,
        error::Error,
        global_ctx::{ArcGlobalCtx, GlobalCtxEvent, NetworkIdentity},
        shrink_dashmap,
        stats_manager::{CounterHandle, LabelSet, LabelType, MetricName},
        stun::StunInfoCollectorTrait,
        PeerId,
    },
    peers::{
        peer_conn::PeerConn,
        peer_rpc::PeerRpcManagerTransport,
        recv_packet_from_chan,
        route_trait::{ForeignNetworkRouteInfoMap, MockRoute, NextHopPolicy, RouteInterface},
        PeerPacketFilter,
    },
    proto::{
        api::instance::{
            self, list_global_foreign_network_response::OneForeignNetwork,
            ListGlobalForeignNetworkResponse,
        },
        peer_rpc::{
            ForeignNetworkRouteInfoEntry, ForeignNetworkRouteInfoKey, RouteForeignNetworkSummary,
        },
    },
    tunnel::{
        self,
        packet_def::{CompressorAlgo, PacketType, ZCPacket},
        Tunnel, TunnelConnector,
    },
};

use super::{
    adaptive_paths,
    create_packet_recv_chan,
    e2e_session::E2eSessionManager,
    encrypt::{Encryptor, NullCipher},
    foreign_network_client::ForeignNetworkClient,
    foreign_network_manager::{ForeignNetworkManager, GlobalForeignNetworkAccessor},
    peer_conn::PeerConnId,
    peer_map::PeerMap,
    peer_ospf_route::PeerRoute,
    peer_rpc::PeerRpcManager,
    relay_scheduler::{DropReason, RelayScheduler, SubmitResult},
    route_trait::{ArcRoute, Route},
    BoxNicPacketFilter, BoxPeerPacketFilter, PacketRecvChan, PacketRecvChanReceiver,
};

struct RpcTransport {
    my_peer_id: PeerId,
    peers: Weak<PeerMap>,
    // TODO: this seems can be removed
    foreign_peers: Mutex<Option<Weak<ForeignNetworkClient>>>,

    packet_recv: Mutex<UnboundedReceiver<ZCPacket>>,
    peer_rpc_tspt_sender: UnboundedSender<ZCPacket>,

    encryptor: Arc<dyn Encryptor>,
}

#[async_trait::async_trait]
impl PeerRpcManagerTransport for RpcTransport {
    fn my_peer_id(&self) -> PeerId {
        self.my_peer_id
    }

    async fn send(&self, mut msg: ZCPacket, dst_peer_id: PeerId) -> Result<(), Error> {
        let peers = self.peers.upgrade().ok_or(Error::Unknown)?;
        // A directly connected same-room peer is never a public server even if
        // it forges feature_flag.is_public_server = true.
        let is_dst_peer_public_server = if peers.has_peer(dst_peer_id) {
            false
        } else {
            peers
                .get_route_peer_info(dst_peer_id)
                .await
                .and_then(|x| x.feature_flag.map(|x| x.is_public_server))
                .unwrap_or(true)
        };
        if !is_dst_peer_public_server {
            self.encryptor
                .encrypt(&mut msg)
                .with_context(|| "encrypt failed")?;
        }
        // send to self and this packet will be forwarded in peer_recv loop
        peers.send_msg_directly(msg, self.my_peer_id).await
    }

    async fn recv(&self) -> Result<ZCPacket, Error> {
        if let Some(o) = self.packet_recv.lock().await.recv().await {
            Ok(o)
        } else {
            Err(Error::Unknown)
        }
    }
}

pub enum RouteAlgoType {
    Ospf,
    None,
}

enum RouteAlgoInst {
    Ospf(Arc<PeerRoute>),
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActualSendPath {
    Direct,
    PlayerRelay,
    PublicRelay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SentPathInfo {
    pub next_hop: PeerId,
    pub path: ActualSendPath,
    pub encapsulated_bytes: u64,
}

#[derive(Default)]
struct P2pTopologyState {
    last_probed_at: std::collections::HashMap<PeerId, Instant>,
    probe_failures: std::collections::HashMap<PeerId, u32>,
    rotation_cursor: usize,
}

struct SelfTxCounters {
    self_tx_packets: CounterHandle,
    self_tx_bytes: CounterHandle,
    app_payload_tx_bytes: CounterHandle,
    compress_tx_bytes_before: CounterHandle,
    compress_tx_bytes_after: CounterHandle,
    compress_tx_bytes_skipped: CounterHandle,
    direct_game_bytes: CounterHandle,
    player_relay_game_bytes: CounterHandle,
    public_relay_game_bytes: CounterHandle,
    control_bytes: CounterHandle,
    send_failed_packets: CounterHandle,
}

pub struct PeerManager {
    my_peer_id: PeerId,

    global_ctx: ArcGlobalCtx,
    nic_channel: PacketRecvChan,

    tasks: Mutex<JoinSet<()>>,

    packet_recv: Arc<Mutex<Option<PacketRecvChanReceiver>>>,

    peers: Arc<PeerMap>,

    peer_rpc_mgr: Arc<PeerRpcManager>,
    peer_rpc_tspt: Arc<RpcTransport>,

    peer_packet_process_pipeline: Arc<RwLock<Vec<BoxPeerPacketFilter>>>,
    nic_packet_process_pipeline: Arc<RwLock<Vec<BoxNicPacketFilter>>>,

    route_algo_inst: RouteAlgoInst,

    foreign_network_manager: Arc<ForeignNetworkManager>,
    foreign_network_client: Arc<ForeignNetworkClient>,

    encryptor: Arc<dyn Encryptor + 'static>,
    data_compress_algo: CompressorAlgo,
    adaptive_compressor: Arc<AdaptiveCompressor>,

    exit_nodes: RwLock<Vec<IpAddr>>,

    reserved_my_peer_id_map: DashMap<String, PeerId>,

    allow_loopback_tunnel: AtomicBool,

    self_tx_counters: SelfTxCounters,

    e2e_sessions: Arc<E2eSessionManager>,

    relay_scheduler: Arc<RelayScheduler>,

    // Peer IDs of explicitly locally-configured outbound foreign public servers
    // dialed via `add_client_tunnel(..., is_directly_connected = true)`.
    trusted_public_servers: Arc<DashSet<PeerId>>,

    // Recently active game-data peers for on-demand P2P topology prioritization.
    active_data_peers: Arc<DashMap<PeerId, Instant>>,

    // Rotation, starvation-prevention, and failure-expansion state for 20-player topology.
    topology_state: std::sync::Mutex<P2pTopologyState>,
}

impl Debug for PeerManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerManager")
            .field("my_peer_id", &self.my_peer_id())
            .field("instance_name", &self.global_ctx.inst_name)
            .field("net_ns", &self.global_ctx.net_ns.name())
            .finish()
    }
}

impl PeerManager {
    pub fn new(
        route_algo: RouteAlgoType,
        global_ctx: ArcGlobalCtx,
        nic_channel: PacketRecvChan,
    ) -> Self {
        let my_peer_id = rand::random();

        let (packet_send, packet_recv) = create_packet_recv_chan();
        let peers = Arc::new(PeerMap::new(
            packet_send.clone(),
            global_ctx.clone(),
            my_peer_id,
        ));

        let encryptor = if global_ctx.get_flags().enable_encryption {
            // 只有在启用加密时才使用工厂函数选择算法
            let algorithm = &global_ctx.get_flags().encryption_algorithm;
            super::encrypt::create_encryptor(
                algorithm,
                global_ctx.get_128_key(),
                global_ctx.get_256_key(),
            )
        } else {
            // disable_encryption = true 时使用 NullCipher
            Arc::new(NullCipher)
        };

        if global_ctx
            .check_network_in_whitelist(&global_ctx.get_network_name())
            .is_err()
        {
            // if local network is not in whitelist, avoid relay data when exist any other route path
            let mut f = global_ctx.get_feature_flags();
            f.avoid_relay_data = true;
            global_ctx.set_feature_flags(f);
        }

        // TODO: remove these because we have impl pipeline processor.
        let (peer_rpc_tspt_sender, peer_rpc_tspt_recv) = mpsc::unbounded_channel();
        let rpc_tspt = Arc::new(RpcTransport {
            my_peer_id,
            peers: Arc::downgrade(&peers),
            foreign_peers: Mutex::new(None),
            packet_recv: Mutex::new(peer_rpc_tspt_recv),
            peer_rpc_tspt_sender,
            encryptor: encryptor.clone(),
        });
        let peer_rpc_mgr = Arc::new(PeerRpcManager::new_with_stats_manager(
            rpc_tspt.clone(),
            global_ctx.stats_manager().clone(),
        ));

        let route_algo_inst = match route_algo {
            RouteAlgoType::Ospf => RouteAlgoInst::Ospf(PeerRoute::new(
                my_peer_id,
                global_ctx.clone(),
                peer_rpc_mgr.clone(),
            )),
            RouteAlgoType::None => RouteAlgoInst::None,
        };

        let foreign_network_manager = Arc::new(ForeignNetworkManager::new(
            my_peer_id,
            global_ctx.clone(),
            packet_send.clone(),
            Self::build_foreign_network_manager_accessor(&peers),
        ));
        let foreign_network_client = Arc::new(ForeignNetworkClient::new(
            global_ctx.clone(),
            packet_send,
            peer_rpc_mgr.clone(),
            my_peer_id,
        ));

        let data_compress_algo = global_ctx
            .get_flags()
            .data_compress_algo()
            .try_into()
            .expect("invalid data compress algo, maybe some features not enabled");

        let exit_nodes = global_ctx.config.get_exit_nodes();

        let e2e_sessions = Arc::new(E2eSessionManager::new(
            my_peer_id,
            Arc::downgrade(&peer_rpc_mgr),
            global_ctx.clone(),
        ));

        let relay_scheduler = Arc::new(RelayScheduler::from_env(
            my_peer_id,
            global_ctx.get_network_name(),
        ));
        let strict_relay_auth =
            adaptive_paths::enabled() || std::env::var("ET_TERRACOTTA_RELAY_AUTH").is_ok();
        global_ctx.set_strict_relay_auth(strict_relay_auth);
        let initial_authorized = relay_scheduler.is_authorized();
        {
            let mut f = global_ctx.get_feature_flags();
            f.deny_relay_data = !initial_authorized;
            if !initial_authorized {
                f.avoid_relay_data = true;
            }
            global_ctx.set_feature_flags(f);
        }
        global_ctx.set_relay_auth_attestation(Some(
            e2e_sessions.sign_relay_attestation(initial_authorized, relay_scheduler.auth_epoch()),
        ));
        let trusted_public_servers = Arc::new(DashSet::new());
        {
            // Use Weak references inside GlobalCtx callbacks to avoid
            // GlobalCtx -> callback -> Arc<E2eSessionManager|PeerMap|ForeignNetworkClient> -> GlobalCtx cycles.
            let e2e_for_verify = Arc::downgrade(&e2e_sessions);
            global_ctx.set_relay_identity_verifier(Arc::new(move |peer_id, identity| {
                e2e_for_verify
                    .upgrade()
                    .map(|e2e| e2e.verify_pinned_identity_if_known(peer_id, identity))
                    .unwrap_or(false)
            }));
        }
        {
            let trusted_set = trusted_public_servers.clone();
            let foreign_for_verify = Arc::downgrade(&foreign_network_client);
            let peers_for_verify = Arc::downgrade(&peers);
            global_ctx.set_trusted_public_server_verifier(Arc::new(move |peer_id| {
                let (Some(foreign), Some(peer_map)) =
                    (foreign_for_verify.upgrade(), peers_for_verify.upgrade())
                else {
                    return false;
                };
                trusted_set.contains(&peer_id)
                    && foreign.get_peer_map().has_peer(peer_id)
                    && !peer_map.has_peer(peer_id)
            }));
        }

        let stats_manager = global_ctx.stats_manager();
        let net_label = LabelSet::new()
            .with_label_type(LabelType::NetworkName(global_ctx.get_network_name()));
        let self_tx_counters = SelfTxCounters {
            self_tx_packets: stats_manager
                .get_counter(MetricName::TrafficPacketsSelfTx, net_label.clone()),
            self_tx_bytes: stats_manager
                .get_counter(MetricName::TrafficBytesSelfTx, net_label.clone()),
            app_payload_tx_bytes: stats_manager
                .get_counter(MetricName::TrafficBytesAppPayloadTx, net_label.clone()),
            compress_tx_bytes_before: stats_manager
                .get_counter(MetricName::CompressionBytesTxBefore, net_label.clone()),
            compress_tx_bytes_after: stats_manager
                .get_counter(MetricName::CompressionBytesTxAfter, net_label.clone()),
            compress_tx_bytes_skipped: stats_manager
                .get_counter(MetricName::CompressionBytesTxSkipped, net_label.clone()),
            direct_game_bytes: stats_manager
                .get_counter(MetricName::TrafficBytesDirectGame, net_label.clone()),
            player_relay_game_bytes: stats_manager
                .get_counter(MetricName::TrafficBytesPlayerRelayGame, net_label.clone()),
            public_relay_game_bytes: stats_manager
                .get_counter(MetricName::TrafficBytesPublicRelayGame, net_label.clone()),
            control_bytes: stats_manager
                .get_counter(MetricName::TrafficBytesControl, net_label.clone()),
            send_failed_packets: stats_manager
                .get_counter(MetricName::TrafficPacketsSendFailed, net_label),
        };

        PeerManager {
            my_peer_id,

            global_ctx,
            nic_channel,

            tasks: Mutex::new(JoinSet::new()),

            packet_recv: Arc::new(Mutex::new(Some(packet_recv))),

            peers,

            peer_rpc_mgr,
            peer_rpc_tspt: rpc_tspt,

            peer_packet_process_pipeline: Arc::new(RwLock::new(Vec::new())),
            nic_packet_process_pipeline: Arc::new(RwLock::new(Vec::new())),

            route_algo_inst,

            foreign_network_manager,
            foreign_network_client,

            encryptor,
            data_compress_algo,
            adaptive_compressor: Arc::new(AdaptiveCompressor::from_env()),

            exit_nodes: RwLock::new(exit_nodes),

            reserved_my_peer_id_map: DashMap::new(),

            allow_loopback_tunnel: AtomicBool::new(true),

            self_tx_counters,

            e2e_sessions,

            relay_scheduler,

            trusted_public_servers,

            active_data_peers: Arc::new(DashMap::new()),

            topology_state: std::sync::Mutex::new(P2pTopologyState::default()),
        }
    }

    pub fn set_allow_loopback_tunnel(&self, allow_loopback_tunnel: bool) {
        self.allow_loopback_tunnel
            .store(allow_loopback_tunnel, std::sync::atomic::Ordering::Relaxed);
    }

    fn build_foreign_network_manager_accessor(
        peer_map: &Arc<PeerMap>,
    ) -> Box<dyn GlobalForeignNetworkAccessor> {
        struct T {
            peer_map: Weak<PeerMap>,
        }

        #[async_trait::async_trait]
        impl GlobalForeignNetworkAccessor for T {
            async fn list_global_foreign_peer(
                &self,
                network_identity: &NetworkIdentity,
            ) -> Vec<PeerId> {
                let Some(peer_map) = self.peer_map.upgrade() else {
                    return vec![];
                };

                peer_map
                    .list_peers_own_foreign_network(network_identity)
                    .await
            }
        }

        Box::new(T {
            peer_map: Arc::downgrade(peer_map),
        })
    }

    async fn add_new_peer_conn(&self, peer_conn: PeerConn) -> Result<(), Error> {
        if self.global_ctx.get_network_identity() != peer_conn.get_network_identity() {
            return Err(Error::SecretKeyError(
                "network identity not match".to_string(),
            ));
        }
        self.peers.add_new_peer_conn(peer_conn).await;
        Ok(())
    }

    pub async fn add_client_tunnel(
        &self,
        tunnel: Box<dyn Tunnel>,
        is_directly_connected: bool,
    ) -> Result<(PeerId, PeerConnId), Error> {
        let mut peer = PeerConn::new(self.my_peer_id, self.global_ctx.clone(), tunnel);
        peer.set_is_hole_punched(!is_directly_connected);
        peer.do_handshake_as_client().await?;
        let conn_id = peer.get_conn_id();
        let peer_id = peer.get_peer_id();
        if peer.get_network_identity().network_name
            == self.global_ctx.get_network_identity().network_name
        {
            self.add_new_peer_conn(peer).await?;
        } else {
            if is_directly_connected {
                self.trusted_public_servers.insert(peer_id);
            }
            self.foreign_network_client.add_new_peer_conn(peer).await;
        }
        Ok((peer_id, conn_id))
    }

    pub fn has_directly_connected_conn(&self, peer_id: PeerId) -> bool {
        if let Some(peer) = self.peers.get_peer_by_id(peer_id) {
            peer.has_directly_connected_conn()
        } else {
            self.foreign_network_client.get_peer_map().has_peer(peer_id)
        }
    }

    #[tracing::instrument]
    pub async fn try_direct_connect<C>(
        &self,
        mut connector: C,
    ) -> Result<(PeerId, PeerConnId), Error>
    where
        C: TunnelConnector + Debug,
    {
        let ns = self.global_ctx.net_ns.clone();
        let t = ns
            .run_async(|| async move { connector.connect().await })
            .await?;
        self.add_client_tunnel(t, true).await
    }

    // avoid loop back to virtual network
    fn check_remote_addr_not_from_virtual_network(
        &self,
        tunnel: &dyn Tunnel,
    ) -> Result<(), anyhow::Error> {
        tracing::info!("check remote addr not from virtual network");
        let Some(tunnel_info) = tunnel.info() else {
            anyhow::bail!("tunnel info is not set");
        };
        let Some(src) = tunnel_info.remote_addr.map(url::Url::from) else {
            anyhow::bail!("tunnel info remote addr is not set");
        };
        if src.scheme() == "ring" {
            return Ok(());
        }
        let Ok(Some(addr)) = src.socket_addrs(|| Some(1)).map(|x| x.first().cloned()) else {
            // if the tunnel is not rely on ip address, skip check
            return Ok(());
        };

        // if no-tun is enabled, the src ip of packet in virtual network is converted to loopback address
        // we already filter out the connection in tcp/quic/kcp proxy so no need check here.
        if addr.ip().is_loopback() {
            // allow other loopback address, good for conn from cdn/l4 connection
            return Ok(());
        }

        if self.global_ctx.is_ip_in_same_network(&addr.ip()) {
            anyhow::bail!(
                "tunnel src {} is from the same network (ignore this error please)",
                addr
            );
        }

        Ok(())
    }

    #[tracing::instrument(ret)]
    pub async fn add_tunnel_as_server(
        &self,
        tunnel: Box<dyn Tunnel>,
        is_directly_connected: bool,
    ) -> Result<(), Error> {
        tracing::info!("add tunnel as server start");
        self.check_remote_addr_not_from_virtual_network(&tunnel)?;

        let mut conn = PeerConn::new(self.my_peer_id, self.global_ctx.clone(), tunnel);
        conn.do_handshake_as_server_ext(|peer, msg| {
            if msg.network_name
                == self.global_ctx.get_network_identity().network_name
            {
                return Ok(());
            }

            if self.global_ctx.config.get_flags().private_mode || self.global_ctx.p2p_only() {
                return Err(Error::SecretKeyError(
                    "foreign-room connections are disabled".to_string(),
                ));
            }

            let mut peer_id = self
                .foreign_network_manager
                .get_network_peer_id(&msg.network_name);
            if peer_id.is_none() {
                peer_id = Some(*self.reserved_my_peer_id_map.entry(msg.network_name.clone()).or_insert_with(|| {
                    rand::random::<PeerId>()
                }).value());
            }
            peer.set_peer_id(peer_id.unwrap());

            tracing::info!(
                ?peer_id,
                ?msg.network_name,
                "handshake as server with foreign network, new peer id: {}, peer id in foreign manager: {:?}",
                peer.get_my_peer_id(), peer_id
            );

            Ok(())
        })
        .await?;

        let peer_network_name = conn.get_network_identity().network_name.clone();

        conn.set_is_hole_punched(!is_directly_connected);

        if peer_network_name == self.global_ctx.get_network_identity().network_name {
            self.add_new_peer_conn(conn).await?;
        } else {
            self.foreign_network_manager.add_peer_conn(conn).await?;
        }

        self.reserved_my_peer_id_map.remove(&peer_network_name);
        shrink_dashmap(&self.reserved_my_peer_id_map, None);

        tracing::info!("add tunnel as server done");
        Ok(())
    }

    async fn try_handle_foreign_network_packet(
        mut packet: ZCPacket,
        my_peer_id: PeerId,
        peer_map: &PeerMap,
        foreign_network_mgr: &ForeignNetworkManager,
    ) -> Result<(), ZCPacket> {
        let pm_header = packet.peer_manager_header().unwrap();
        if pm_header.packet_type != PacketType::ForeignNetworkPacket as u8 {
            return Err(packet);
        }

        let from_peer_id = pm_header.from_peer_id.get();
        let to_peer_id = pm_header.to_peer_id.get();

        let foreign_hdr = packet.foreign_network_hdr().unwrap();
        let foreign_network_name = foreign_hdr.get_network_name(packet.payload());
        let foreign_peer_id = foreign_hdr.get_dst_peer_id();

        let foreign_network_my_peer_id =
            foreign_network_mgr.get_network_peer_id(&foreign_network_name);

        let buf_len = packet.buf_len();
        let stats_manager = peer_map.get_global_ctx().stats_manager().clone();
        let label_set =
            LabelSet::new().with_label_type(LabelType::NetworkName(foreign_network_name.clone()));
        let add_counter = move |bytes_metric, packets_metric| {
            stats_manager
                .get_counter(bytes_metric, label_set.clone())
                .add(buf_len as u64);
            stats_manager.get_counter(packets_metric, label_set).inc();
        };

        // NOTICE: the to peer id is modified by the src from foreign network my peer id to the origin my peer id
        if to_peer_id == my_peer_id {
            // packet sent from other peer to me, extract the inner packet and forward it
            add_counter(
                MetricName::TrafficBytesForeignForwardRx,
                MetricName::TrafficPacketsForeignForwardRx,
            );
            if let Err(e) = foreign_network_mgr
                .send_msg_to_peer(
                    &foreign_network_name,
                    foreign_peer_id,
                    packet.foreign_network_packet(),
                )
                .await
            {
                tracing::debug!(
                    ?e,
                    ?foreign_network_name,
                    ?foreign_peer_id,
                    "foreign network mgr send_msg_to_peer failed"
                );
            }
            Ok(())
        } else if Some(from_peer_id) == foreign_network_my_peer_id {
            // to_peer_id is my peer id for the foreign network, need to convert to the origin my_peer_id of dst
            let Some(to_peer_id) = peer_map
                .get_origin_my_peer_id(&foreign_network_name, to_peer_id)
                .await
            else {
                tracing::debug!(
                    ?foreign_network_name,
                    ?to_peer_id,
                    "cannot find origin my peer id for foreign network."
                );
                return Err(packet);
            };

            add_counter(
                MetricName::TrafficBytesForeignForwardTx,
                MetricName::TrafficPacketsForeignForwardTx,
            );

            // modify the to_peer id from foreign network my peer id to the origin my peer id
            packet
                .mut_peer_manager_header()
                .unwrap()
                .to_peer_id
                .set(to_peer_id);

            // packet is generated from foreign network mgr and should be forward to other peer
            if let Err(e) = peer_map
                .send_msg(packet, to_peer_id, NextHopPolicy::LeastHop)
                .await
            {
                tracing::debug!(
                    ?e,
                    ?to_peer_id,
                    "send_msg_directly failed when forward local generated foreign network packet"
                );
            }
            Ok(())
        } else {
            // target is not me, forward it. try get origin peer id
            add_counter(
                MetricName::TrafficBytesForeignForwardForwarded,
                MetricName::TrafficPacketsForeignForwardForwarded,
            );
            Err(packet)
        }
    }

    async fn start_peer_recv(&self) {
        let mut recv = self.packet_recv.lock().await.take().unwrap();
        let my_peer_id = self.my_peer_id;
        let peers = self.peers.clone();
        let pipe_line = self.peer_packet_process_pipeline.clone();
        let foreign_client = self.foreign_network_client.clone();
        let foreign_mgr = self.foreign_network_manager.clone();
        let encryptor = self.encryptor.clone();
        let compress_algo = self.data_compress_algo;
        let adaptive_compressor = self.adaptive_compressor.clone();
        let e2e_sessions = self.e2e_sessions.clone();
        let relay_scheduler = self.relay_scheduler.clone();
        let active_data_peers = self.active_data_peers.clone();
        let acl_filter = self.global_ctx.get_acl_filter().clone();
        let global_ctx = self.global_ctx.clone();
        let stats_mgr = self.global_ctx.stats_manager().clone();
        let route = self.get_route();

        let label_set =
            LabelSet::new().with_label_type(LabelType::NetworkName(global_ctx.get_network_name()));

        let self_tx_bytes = self.self_tx_counters.self_tx_bytes.clone();
        let self_tx_packets = self.self_tx_counters.self_tx_packets.clone();
        let app_payload_tx_bytes = self.self_tx_counters.app_payload_tx_bytes.clone();
        let self_rx_bytes =
            stats_mgr.get_counter(MetricName::TrafficBytesSelfRx, label_set.clone());
        let self_rx_packets =
            stats_mgr.get_counter(MetricName::TrafficPacketsSelfRx, label_set.clone());
        let forward_tx_bytes =
            stats_mgr.get_counter(MetricName::TrafficBytesForwarded, label_set.clone());
        let forward_tx_packets =
            stats_mgr.get_counter(MetricName::TrafficPacketsForwarded, label_set.clone());

        let compress_tx_bytes_before = self.self_tx_counters.compress_tx_bytes_before.clone();
        let compress_tx_bytes_after = self.self_tx_counters.compress_tx_bytes_after.clone();
        let compress_tx_bytes_skipped = self.self_tx_counters.compress_tx_bytes_skipped.clone();
        let direct_game_bytes = self.self_tx_counters.direct_game_bytes.clone();
        let player_relay_game_bytes = self.self_tx_counters.player_relay_game_bytes.clone();
        let public_relay_game_bytes = self.self_tx_counters.public_relay_game_bytes.clone();
        let control_bytes = self.self_tx_counters.control_bytes.clone();
        let send_failed_packets = self.self_tx_counters.send_failed_packets.clone();
        let compress_rx_bytes_before =
            stats_mgr.get_counter(MetricName::CompressionBytesRxBefore, label_set.clone());
        let compress_rx_bytes_after =
            stats_mgr.get_counter(MetricName::CompressionBytesRxAfter, label_set.clone());

        self.tasks.lock().await.spawn(async move {
            tracing::trace!("start_peer_recv");
            while let Ok(ret) = recv_packet_from_chan(&mut recv).await {
                let Err(mut ret) =
                    Self::try_handle_foreign_network_packet(ret, my_peer_id, &peers, &foreign_mgr)
                        .await
                else {
                    continue;
                };

                let buf_len = ret.buf_len();
                let Some(hdr) = ret.mut_peer_manager_header() else {
                    tracing::warn!(?ret, "invalid packet, skip");
                    continue;
                };

                tracing::trace!(?hdr, "peer recv a packet...");
                let from_peer_id = hdr.from_peer_id.get();
                let to_peer_id = hdr.to_peer_id.get();
                if to_peer_id != my_peer_id {
                    if hdr.forward_counter > 7 {
                        tracing::warn!(?hdr, "forward counter exceed, drop packet");
                        continue;
                    }

                    if hdr.forward_counter > 2 && hdr.is_latency_first() {
                        tracing::trace!(?hdr, "set_latency_first false because too many hop");
                        hdr.set_latency_first(false);
                    }

                    hdr.forward_counter += 1;

                    let pkt_type = hdr.packet_type;
                    let is_game_data = pkt_type == PacketType::Data as u8
                        || pkt_type == PacketType::KcpSrc as u8
                        || pkt_type == PacketType::KcpDst as u8;
                    let payload_len = ret.payload_len() as u64;
                    if from_peer_id == my_peer_id {
                        relay_scheduler.record_local_traffic(buf_len as u64);
                        compress_tx_bytes_before.add(buf_len as u64);

                        if is_game_data {
                            app_payload_tx_bytes.add(payload_len);
                            active_data_peers.insert(to_peer_id, Instant::now());
                            if let Ok(AdaptiveCompressOutcome::SkippedAdaptive) =
                                adaptive_compressor
                                    .compress_adaptive_for(to_peer_id, pkt_type, &mut ret, compress_algo)
                                    .await
                            {
                                compress_tx_bytes_skipped.add(buf_len as u64);
                            }
                            let _ = encryptor.encrypt(&mut ret);
                        }

                        compress_tx_bytes_after.add(ret.buf_len() as u64);
                    } else {
                        // Pure relay hop: enforce local authorization, bounded
                        // fair pacing, and local game traffic priority.
                        let next_hop_congested = peers.is_peer_congested(to_peer_id);
                        match relay_scheduler.submit(
                            ret,
                            from_peer_id,
                            to_peer_id,
                            next_hop_congested,
                        ) {
                            SubmitResult::SendNow(pkt) => {
                                ret = pkt;
                            }
                            SubmitResult::Queued => {
                                continue;
                            }
                            SubmitResult::Dropped(DropReason::Unauthorized) => {
                                tracing::debug!(
                                    ?from_peer_id,
                                    ?to_peer_id,
                                    buf_len,
                                    "relay packet dropped: unauthorized"
                                );
                                continue;
                            }
                            SubmitResult::Dropped(reason) => {
                                tracing::debug!(
                                    ?from_peer_id,
                                    ?to_peer_id,
                                    buf_len,
                                    ?reason,
                                    "relay packet dropped: rate limit exceeded"
                                );
                                continue;
                            }
                        }
                    }

                    let is_relay_hop = from_peer_id != my_peer_id;
                    tracing::trace!(?to_peer_id, ?my_peer_id, "need forward");
                    let send_res = Self::send_msg_internal(
                        &peers,
                        &foreign_client,
                        &global_ctx,
                        ret,
                        to_peer_id,
                    )
                    .await;
                    match send_res {
                        Ok(sent_info) => {
                            if is_relay_hop {
                                forward_tx_bytes.add(sent_info.encapsulated_bytes);
                                forward_tx_packets.inc();
                                relay_scheduler.record_send_result(true);
                            } else {
                                self_tx_bytes.add(sent_info.encapsulated_bytes);
                                self_tx_packets.inc();
                                if is_game_data {
                                    match sent_info.path {
                                        ActualSendPath::Direct => {
                                            direct_game_bytes.add(sent_info.encapsulated_bytes);
                                        }
                                        ActualSendPath::PlayerRelay => {
                                            player_relay_game_bytes.add(sent_info.encapsulated_bytes);
                                        }
                                        ActualSendPath::PublicRelay => {
                                            public_relay_game_bytes.add(sent_info.encapsulated_bytes);
                                        }
                                    }
                                } else {
                                    control_bytes.add(sent_info.encapsulated_bytes);
                                }
                            }
                        }
                        Err(e) => {
                            send_failed_packets.inc();
                            if is_relay_hop {
                                relay_scheduler.record_send_result(false);
                            }
                            tracing::error!(?e, ?to_peer_id, ?from_peer_id, "forward packet error");
                        }
                    }
                } else {
                    relay_scheduler.record_local_traffic(buf_len as u64);
                    if let Err(e) = encryptor.decrypt(&mut ret) {
                        tracing::error!(?e, "decrypt failed");
                        continue;
                    }

                    self_rx_bytes.add(buf_len as u64);
                    self_rx_packets.inc();
                    compress_rx_bytes_before.add(buf_len as u64);

                    if let Err(e) = e2e_sessions.try_unseal(&mut ret, from_peer_id) {
                        tracing::debug!(?e, ?from_peer_id, "e2e unseal failed, drop packet");
                        continue;
                    }

                    let compressor = DefaultCompressor {};
                    if let Err(e) = compressor.decompress(&mut ret).await {
                        tracing::error!(?e, "decompress failed");
                        continue;
                    }

                    compress_rx_bytes_after.add(ret.buf_len() as u64);

                    if global_ctx.room_ingress_only()
                        && ret.peer_manager_header().is_some_and(|header| header.packet_type == PacketType::Data as u8)
                    {
                        let local = match ret.payload().first().map(|byte| byte >> 4) {
                            Some(4) => pnet::packet::ipv4::Ipv4Packet::new(ret.payload())
                                .is_some_and(|packet| Some(packet.get_destination()) == global_ctx.get_ipv4().map(|ip| ip.address())),
                            Some(6) => pnet::packet::ipv6::Ipv6Packet::new(ret.payload())
                                .is_some_and(|packet| Some(packet.get_destination()) == global_ctx.get_ipv6().map(|ip| ip.address())),
                            _ => false,
                        };
                        if !local {
                            continue;
                        }
                    }


                    if !acl_filter.process_packet_with_acl(
                        &ret,
                        true,
                        global_ctx.get_ipv4().map(|x| x.address()),
                        global_ctx.get_ipv6().map(|x| x.address()),
                        &route,
                    ) {
                        continue;
                    }

                    let mut processed = false;
                    let mut zc_packet = Some(ret);
                    for (idx, pipeline) in pipe_line.read().await.iter().rev().enumerate() {
                        tracing::trace!(?zc_packet, ?idx, "try_process_packet_from_peer");
                        zc_packet = pipeline
                            .try_process_packet_from_peer(zc_packet.unwrap())
                            .await;
                        if zc_packet.is_none() {
                            processed = true;
                            break;
                        }
                    }
                    if !processed {
                        tracing::error!(?zc_packet, "unhandled packet");
                    }
                }
            }
            panic!("done_peer_recv");
        });
    }

    pub async fn add_packet_process_pipeline(&self, pipeline: BoxPeerPacketFilter) {
        // newest pipeline will be executed first
        self.peer_packet_process_pipeline
            .write()
            .await
            .push(pipeline);
    }

    pub async fn add_nic_packet_process_pipeline(&self, pipeline: BoxNicPacketFilter) {
        // newest pipeline will be executed first
        self.nic_packet_process_pipeline
            .write()
            .await
            .push(pipeline);
    }

    async fn init_packet_process_pipeline(&self) {
        // for tun/tap ip/eth packet.
        struct NicPacketProcessor {
            nic_channel: PacketRecvChan,
        }
        #[async_trait::async_trait]
        impl PeerPacketFilter for NicPacketProcessor {
            async fn try_process_packet_from_peer(&self, packet: ZCPacket) -> Option<ZCPacket> {
                let hdr = packet.peer_manager_header().unwrap();
                if hdr.packet_type == PacketType::Data as u8 && !hdr.is_not_send_to_tun() {
                    tracing::trace!(?packet, "send packet to nic channel");
                    // TODO: use a function to get the body ref directly for zero copy
                    let _ = self.nic_channel.send(packet).await;
                    None
                } else {
                    Some(packet)
                }
            }
        }
        self.add_packet_process_pipeline(Box::new(NicPacketProcessor {
            nic_channel: self.nic_channel.clone(),
        }))
        .await;

        // for peer rpc packet
        struct PeerRpcPacketProcessor {
            peer_rpc_tspt_sender: UnboundedSender<ZCPacket>,
        }

        #[async_trait::async_trait]
        impl PeerPacketFilter for PeerRpcPacketProcessor {
            async fn try_process_packet_from_peer(&self, packet: ZCPacket) -> Option<ZCPacket> {
                let hdr = packet.peer_manager_header().unwrap();
                if hdr.packet_type == PacketType::TaRpc as u8
                    || hdr.packet_type == PacketType::RpcReq as u8
                    || hdr.packet_type == PacketType::RpcResp as u8
                {
                    self.peer_rpc_tspt_sender.send(packet).unwrap();
                    None
                } else {
                    Some(packet)
                }
            }
        }
        self.add_packet_process_pipeline(Box::new(PeerRpcPacketProcessor {
            peer_rpc_tspt_sender: self.peer_rpc_tspt.peer_rpc_tspt_sender.clone(),
        }))
        .await;
    }

    pub async fn add_route<T>(&self, route: T)
    where
        T: Route + PeerPacketFilter + Send + Sync + Clone + 'static,
    {
        // for route
        self.add_packet_process_pipeline(Box::new(route.clone()))
            .await;

        struct Interface {
            my_peer_id: PeerId,
            peers: Weak<PeerMap>,
            foreign_network_client: Weak<ForeignNetworkClient>,
            foreign_network_manager: Weak<ForeignNetworkManager>,
        }

        #[async_trait]
        impl RouteInterface for Interface {
            async fn list_peers(&self) -> Vec<PeerId> {
                let Some(foreign_client) = self.foreign_network_client.upgrade() else {
                    return vec![];
                };

                let Some(peer_map) = self.peers.upgrade() else {
                    return vec![];
                };

                let mut peers = foreign_client.list_public_peers().await;
                peers.extend(peer_map.list_peers_with_conn().await);
                peers
            }

            fn my_peer_id(&self) -> PeerId {
                self.my_peer_id
            }

            async fn list_foreign_networks(&self) -> ForeignNetworkRouteInfoMap {
                let ret = DashMap::new();
                let Some(foreign_mgr) = self.foreign_network_manager.upgrade() else {
                    return ret;
                };

                let networks = foreign_mgr.list_foreign_networks().await;
                for (network_name, info) in networks.foreign_networks.iter() {
                    if info.peers.is_empty() {
                        continue;
                    }

                    let last_update = foreign_mgr
                        .get_foreign_network_last_update(network_name)
                        .unwrap_or(SystemTime::now());
                    ret.insert(
                        ForeignNetworkRouteInfoKey {
                            peer_id: self.my_peer_id,
                            network_name: network_name.clone(),
                        },
                        ForeignNetworkRouteInfoEntry {
                            foreign_peer_ids: info.peers.iter().map(|x| x.peer_id).collect(),
                            last_update: Some(last_update.into()),
                            version: 0,
                            network_secret_digest: info.network_secret_digest.clone(),
                            my_peer_id_for_this_network: info.my_peer_id_for_this_network,
                        },
                    );
                }
                ret
            }
        }

        let my_peer_id = self.my_peer_id;
        let _route_id = route
            .open(Box::new(Interface {
                my_peer_id,
                peers: Arc::downgrade(&self.peers),
                foreign_network_client: Arc::downgrade(&self.foreign_network_client),
                foreign_network_manager: Arc::downgrade(&self.foreign_network_manager),
            }))
            .await
            .unwrap();

        let arc_route: ArcRoute = Arc::new(Box::new(route));
        self.peers.add_route(arc_route).await;
    }

    pub fn get_route(&self) -> Box<dyn Route + Send + Sync + 'static> {
        match &self.route_algo_inst {
            RouteAlgoInst::Ospf(route) => Box::new(route.clone()),
            RouteAlgoInst::None => Box::new(MockRoute {}),
        }
    }

    pub async fn list_routes(&self) -> Vec<instance::Route> {
        self.get_route().list_routes().await
    }

    pub async fn get_route_peer_info_last_update_time(&self) -> Instant {
        self.get_route().get_peer_info_last_update_time().await
    }

    pub async fn dump_route(&self) -> String {
        self.get_route().dump().await
    }

    pub async fn list_global_foreign_network(&self) -> ListGlobalForeignNetworkResponse {
        let mut resp = ListGlobalForeignNetworkResponse::default();
        let ret = self.get_route().list_foreign_network_info().await;
        for info in ret.infos.iter() {
            let entry = resp
                .foreign_networks
                .entry(info.key.as_ref().unwrap().peer_id)
                .or_insert_with(Default::default);
            let Some(route_info) = info.value.as_ref() else {
                continue;
            };

            let f = OneForeignNetwork {
                network_name: info.key.as_ref().unwrap().network_name.clone(),
                peer_ids: route_info.foreign_peer_ids.clone(),
                last_updated: format!("{}", route_info.last_update.unwrap()),
                version: route_info.version,
            };

            entry.foreign_networks.push(f);
        }

        resp
    }

    pub async fn get_foreign_network_summary(&self) -> RouteForeignNetworkSummary {
        self.get_route().get_foreign_network_summary().await
    }

    async fn run_nic_packet_process_pipeline(&self, data: &mut ZCPacket) {
        if !self.global_ctx.get_acl_filter().process_packet_with_acl(
            data,
            false,
            None,
            None,
            &self.get_route(),
        ) {
            return;
        }

        for pipeline in self.nic_packet_process_pipeline.read().await.iter().rev() {
            let _ = pipeline.try_process_packet_from_nic(data).await;
        }
    }

    pub async fn remove_nic_packet_process_pipeline(&self, id: String) -> Result<(), Error> {
        let mut pipelines = self.nic_packet_process_pipeline.write().await;
        if let Some(pos) = pipelines.iter().position(|x| x.id() == id) {
            pipelines.remove(pos);
            Ok(())
        } else {
            Err(Error::NotFound)
        }
    }

    fn get_next_hop_policy(is_first_latency: bool) -> NextHopPolicy {
        if is_first_latency {
            NextHopPolicy::LeastCost
        } else {
            NextHopPolicy::LeastHop
        }
    }

    async fn check_p2p_only_before_send(&self, dst_peer_id: PeerId) -> Result<(), Error> {
        // p2p-only originally rejected anything without a direct conn, which
        // also killed room-relayed traffic: host<->guest across a mutual-aid
        // relay is routed by definition. The flag now keeps its real promise —
        // "never push my traffic through a stranger" — by requiring the
        // destination to exist in the room's own routing table (learned via
        // authenticated OSPF inside this room) even when the first hop is a
        // relay. Peers with no room route at all (public-server-only
        // situations) are still refused.
        if self.global_ctx.p2p_only()
            && !self.peers.has_peer(dst_peer_id)
            && self.peers.get_route_peer_info(dst_peer_id).await.is_none()
        {
            return Err(Error::RouteError(None));
        }
        Ok(())
    }

    fn record_local_tx_success(
        &self,
        payload_len: u64,
        raw_len: u64,
        compressed_len: u64,
        compress_outcome: Option<AdaptiveCompressOutcome>,
        sent_info: &SentPathInfo,
        is_game_data: bool,
    ) {
        if is_game_data {
            self.self_tx_counters.app_payload_tx_bytes.add(payload_len);
        }
        if raw_len > 0 {
            self.self_tx_counters.compress_tx_bytes_before.add(raw_len);
            if compress_outcome == Some(AdaptiveCompressOutcome::SkippedAdaptive) {
                self.self_tx_counters.compress_tx_bytes_skipped.add(raw_len);
            }
            self.self_tx_counters
                .compress_tx_bytes_after
                .add(compressed_len);
        }
        self.relay_scheduler
            .record_local_traffic(sent_info.encapsulated_bytes);
        self.self_tx_counters
            .self_tx_bytes
            .add(sent_info.encapsulated_bytes);
        self.self_tx_counters.self_tx_packets.inc();
        if is_game_data {
            match sent_info.path {
                ActualSendPath::Direct => {
                    self.self_tx_counters
                        .direct_game_bytes
                        .add(sent_info.encapsulated_bytes);
                }
                ActualSendPath::PlayerRelay => {
                    self.self_tx_counters
                        .player_relay_game_bytes
                        .add(sent_info.encapsulated_bytes);
                }
                ActualSendPath::PublicRelay => {
                    self.self_tx_counters
                        .public_relay_game_bytes
                        .add(sent_info.encapsulated_bytes);
                }
            }
        } else {
            self.self_tx_counters
                .control_bytes
                .add(sent_info.encapsulated_bytes);
        }
    }

    pub async fn send_msg_for_proxy(
        &self,
        mut msg: ZCPacket,
        dst_peer_id: PeerId,
    ) -> Result<(), Error> {
        if let Err(e) = self.check_p2p_only_before_send(dst_peer_id).await {
            self.self_tx_counters.send_failed_packets.inc();
            return Err(e);
        }

        let raw_len = msg.buf_len() as u64;
        let payload_len = msg.payload_len() as u64;
        self.active_data_peers.insert(dst_peer_id, Instant::now());

        let outcome = match self.try_compress_encrypt_and_seal(&mut msg, dst_peer_id).await {
            Ok(outcome) => outcome,
            Err(e) => {
                self.self_tx_counters.send_failed_packets.inc();
                return Err(e);
            }
        };

        let msg_len = msg.buf_len() as u64;
        match Self::send_msg_internal(
            &self.peers,
            &self.foreign_network_client,
            &self.global_ctx,
            msg,
            dst_peer_id,
        )
        .await
        {
            Ok(sent_info) => {
                self.record_local_tx_success(
                    payload_len,
                    raw_len,
                    msg_len,
                    Some(outcome),
                    &sent_info,
                    true,
                );
                Ok(())
            }
            Err(e) => {
                self.self_tx_counters.send_failed_packets.inc();
                Err(e)
            }
        }
    }

    async fn send_msg_internal(
        peers: &Arc<PeerMap>,
        foreign_network_client: &Arc<ForeignNetworkClient>,
        global_ctx: &ArcGlobalCtx,
        msg: ZCPacket,
        dst_peer_id: PeerId,
    ) -> Result<SentPathInfo, Error> {
        let encapsulated_bytes = msg.buf_len() as u64;
        let policy =
            Self::get_next_hop_policy(msg.peer_manager_header().unwrap().is_latency_first());

        if let Some(gateway) = peers.get_gateway_peer_id(dst_peer_id, policy.clone()).await {
            if peers.has_peer(gateway) {
                peers.send_msg_directly(msg, gateway).await?;
                let path = if gateway == dst_peer_id {
                    ActualSendPath::Direct
                } else if global_ctx.is_trusted_public_server(gateway) {
                    ActualSendPath::PublicRelay
                } else {
                    ActualSendPath::PlayerRelay
                };
                Ok(SentPathInfo {
                    next_hop: gateway,
                    path,
                    encapsulated_bytes,
                })
            } else if foreign_network_client.has_next_hop(gateway) {
                foreign_network_client.send_msg(msg, gateway).await?;
                Ok(SentPathInfo {
                    next_hop: gateway,
                    path: ActualSendPath::PublicRelay,
                    encapsulated_bytes,
                })
            } else {
                tracing::warn!(
                    ?gateway,
                    ?dst_peer_id,
                    "cannot send msg to peer through gateway"
                );
                Err(Error::RouteError(None))
            }
        } else if foreign_network_client.has_next_hop(dst_peer_id) {
            foreign_network_client.send_msg(msg, dst_peer_id).await?;
            Ok(SentPathInfo {
                next_hop: dst_peer_id,
                path: ActualSendPath::PublicRelay,
                encapsulated_bytes,
            })
        } else {
            tracing::debug!(?dst_peer_id, "no gateway for peer");
            Err(Error::RouteError(None))
        }
    }

    pub async fn get_msg_dst_peer(&self, addr: &IpAddr) -> (Vec<PeerId>, bool) {
        match addr {
            IpAddr::V4(ipv4_addr) => self.get_msg_dst_peer_ipv4(ipv4_addr).await,
            IpAddr::V6(ipv6_addr) => self.get_msg_dst_peer_ipv6(ipv6_addr).await,
        }
    }

    pub async fn get_msg_dst_peer_ipv4(&self, ipv4_addr: &Ipv4Addr) -> (Vec<PeerId>, bool) {
        let mut is_exit_node = false;
        let mut dst_peers = vec![];
        let network_length = self
            .global_ctx
            .get_ipv4()
            .map(|x| x.network_length())
            .unwrap_or(24);
        let ipv4_inet = cidr::Ipv4Inet::new(*ipv4_addr, network_length).unwrap();
        if ipv4_addr.is_broadcast()
            || ipv4_addr.is_multicast()
            || *ipv4_addr == ipv4_inet.last_address()
        {
            dst_peers.extend(self.peers.list_routes().await.iter().filter_map(|x| {
                if *x.key() != self.my_peer_id {
                    Some(*x.key())
                } else {
                    None
                }
            }));
        } else if let Some(peer_id) = self.peers.get_peer_id_by_ipv4(ipv4_addr).await {
            dst_peers.push(peer_id);
        } else if !self
            .global_ctx
            .is_ip_in_same_network(&std::net::IpAddr::V4(*ipv4_addr))
        {
            for exit_node in self.exit_nodes.read().await.iter() {
                let IpAddr::V4(exit_node) = exit_node else {
                    continue;
                };
                if let Some(peer_id) = self.peers.get_peer_id_by_ipv4(exit_node).await {
                    dst_peers.push(peer_id);
                    is_exit_node = true;
                    break;
                }
            }
        }
        #[cfg(target_env = "ohos")]
        {
            if dst_peers.is_empty()
                && !self
                    .global_ctx
                    .is_ip_in_same_network(&std::net::IpAddr::V4(*ipv4_addr))
            {
                tracing::trace!("no peer id for ipv4: {}, set exit_node for ohos", ipv4_addr);
                dst_peers.push(self.my_peer_id.clone());
                is_exit_node = true;
            }
        }
        (dst_peers, is_exit_node)
    }

    pub async fn get_msg_dst_peer_ipv6(&self, ipv6_addr: &Ipv6Addr) -> (Vec<PeerId>, bool) {
        let mut is_exit_node = false;
        let mut dst_peers = vec![];
        let network_length = self
            .global_ctx
            .get_ipv6()
            .map(|x| x.network_length())
            .unwrap_or(64);
        let ipv6_inet = cidr::Ipv6Inet::new(*ipv6_addr, network_length).unwrap();
        if ipv6_addr.is_multicast() || *ipv6_addr == ipv6_inet.last_address() {
            dst_peers.extend(self.peers.list_routes().await.iter().map(|x| *x.key()));
        } else if let Some(peer_id) = self.peers.get_peer_id_by_ipv6(ipv6_addr).await {
            dst_peers.push(peer_id);
        } else if !ipv6_addr.is_unicast_link_local() {
            // NOTE: never route link local address to exit node.
            for exit_node in self.exit_nodes.read().await.iter() {
                let IpAddr::V6(exit_node) = exit_node else {
                    continue;
                };
                if let Some(peer_id) = self.peers.get_peer_id_by_ipv6(exit_node).await {
                    dst_peers.push(peer_id);
                    is_exit_node = true;
                    break;
                }
            }
        }

        (dst_peers, is_exit_node)
    }

    pub async fn try_compress_and_encrypt(
        compress_algo: CompressorAlgo,
        encryptor: &Arc<dyn Encryptor + 'static>,
        msg: &mut ZCPacket,
    ) -> Result<(), Error> {
        let compressor = DefaultCompressor {};
        compressor
            .compress(msg, compress_algo)
            .await
            .with_context(|| "compress failed")?;
        encryptor.encrypt(msg).with_context(|| "encrypt failed")?;
        Ok(())
    }

    // e2e envelope goes after compression and before the room cipher: the
    // receiver unwraps in reverse (room cipher -> envelope -> decompress), so
    // the compressor's pre-image length check against pm_header.len keeps
    // working. Sealing needs a concrete dst, so this path only replaces the
    // shared helper where the destination is a single known peer.
    async fn try_compress_encrypt_and_seal(
        &self,
        msg: &mut ZCPacket,
        dst_peer_id: PeerId,
    ) -> Result<AdaptiveCompressOutcome, Error> {
        let pkt_type = msg
            .peer_manager_header()
            .map(|h| h.packet_type)
            .unwrap_or(0);
        let outcome = self
            .adaptive_compressor
            .compress_adaptive_for(dst_peer_id, pkt_type, msg, self.data_compress_algo)
            .await
            .with_context(|| "compress failed")?;
        let sealed = self.e2e_sessions.seal_if_established(msg, dst_peer_id);
        if cfg!(feature = "wireguard") && dst_peer_id != self.my_peer_id && !sealed {
            return Err(anyhow::anyhow!("e2e handshake pending for peer {dst_peer_id}").into());
        }
        self.encryptor.encrypt(msg).with_context(|| "encrypt failed")?;
        Ok(outcome)
    }

    pub fn mark_peer_data_active(&self, peer_id: PeerId) {
        self.active_data_peers.insert(peer_id, Instant::now());
    }

    pub fn record_p2p_probe_outcome(&self, peer_id: PeerId, succeeded: bool) {
        let mut st = self.topology_state.lock().unwrap();
        st.last_probed_at.insert(peer_id, Instant::now());
        if succeeded {
            st.probe_failures.remove(&peer_id);
        } else {
            let entry = st.probe_failures.entry(peer_id).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }

    /// On-demand P2P topology prioritization with quality sorting, verified relay eligibility,
    /// fair anti-starvation rotation, failure-driven dynamic expansion, and automatic convergence.
    pub fn prioritize_p2p_peers(
        &self,
        candidates: Vec<PeerId>,
        routes: &[instance::Route],
    ) -> Vec<PeerId> {
        if candidates.len() <= 6 {
            return candidates;
        }
        let now = Instant::now();
        self.active_data_peers
            .retain(|_, ts| now.duration_since(*ts) <= std::time::Duration::from_secs(60));

        let mut st = self.topology_state.lock().unwrap();
        let active_set: std::collections::HashSet<PeerId> = candidates.iter().copied().collect();
        st.last_probed_at.retain(|k, _| active_set.contains(k));
        st.probe_failures.retain(|k, _| active_set.contains(k));

        let mut tier_primary = Vec::new();
        let mut tier_relay: Vec<(PeerId, u32, u32, u64)> = Vec::new();
        let mut tier_idle: Vec<(PeerId, u32, u64)> = Vec::new();
        let mut host_direct = true;
        let strict_relay = self.global_ctx.strict_relay_auth();
        let e2e_verified: std::collections::HashSet<PeerId> = self
            .e2e_sessions
            .get_e2e_status()
            .peers
            .into_iter()
            .filter(|p| p.has_active_session)
            .map(|p| p.peer_id)
            .collect();

        for peer_id in candidates {
            let route = routes.iter().find(|r| r.peer_id == peer_id);
            let is_host = route.is_some_and(|r| {
                r.hostname.starts_with("terralink-room-")
                    || r.hostname.starts_with("scaffolding-mc-server-")
                    || r.ipv4_addr
                        .as_ref()
                        .and_then(|ip| ip.address.as_ref())
                        .is_some_and(|a| a.addr == u32::from(Ipv4Addr::new(10, 144, 144, 1)))
            });
            if is_host {
                host_direct = self.peers.has_peer(peer_id);
            }
            let is_active = self.active_data_peers.contains_key(&peer_id);
            if is_host || is_active {
                tier_primary.push(peer_id);
                continue;
            }

            let fails = st.probe_failures.get(&peer_id).copied().unwrap_or(0);
            let age_ms = st
                .last_probed_at
                .get(&peer_id)
                .map(|t| now.duration_since(*t).as_millis() as u64)
                .unwrap_or(u64::MAX / 2);
            let lat_ms = route
                .map(|r| {
                    r.path_latency_latency_first
                        .unwrap_or(r.path_latency)
                        .max(0) as u32
                })
                .unwrap_or(500);

            // Require actual relay authorization signal (reject deny_relay_data, avoid_relay_data,
            // public servers, and unauthenticated peers when strict relay auth is active).
            let flag_allows = route.is_some_and(|r| {
                r.feature_flag
                    .map(|f| !f.deny_relay_data && !f.avoid_relay_data && !f.is_public_server)
                    .unwrap_or(false)
            });
            let auth_verified = !strict_relay || e2e_verified.contains(&peer_id);
            if flag_allows && auth_verified {
                tier_relay.push((peer_id, fails, lat_ms, age_ms));
            } else {
                tier_idle.push((peer_id, fails, age_ms));
            }
        }

        // Dynamic expansion when initial candidates fail or host lacks a direct connection;
        // converges back to compact (3 relay + 2 idle) once healthy.
        let failed_relays = tier_relay.iter().filter(|(_, f, _, _)| *f > 0).count();
        let relay_budget = if failed_relays > 0 || !host_direct {
            (3 + failed_relays.saturating_mul(2) + if !host_direct { 2 } else { 0 })
                .min(tier_relay.len())
        } else {
            3.min(tier_relay.len())
        };
        let idle_budget = if failed_relays > 0 || !host_direct {
            4.min(tier_idle.len())
        } else {
            2.min(tier_idle.len())
        };

        // Sort relay candidates: healthy first, starved (>30s unprobed) promoted, then lowest latency.
        const STARVATION_MS: u64 = 30_000;
        tier_relay.sort_by(|a, b| {
            let a_bad = a.1 >= 2;
            let b_bad = b.1 >= 2;
            let a_starved = a.3 >= STARVATION_MS;
            let b_starved = b.3 >= STARVATION_MS;
            a_bad
                .cmp(&b_bad)
                .then_with(|| b_starved.cmp(&a_starved))
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| b.3.cmp(&a.3))
        });

        // Fair rotation across non-failed relay candidates so candidates beyond index 2
        // still get probed across cycles.
        let mut chosen_relays = Vec::with_capacity(relay_budget);
        if !tier_relay.is_empty() && relay_budget > 0 {
            let healthy_count = tier_relay.iter().take_while(|r| r.1 == 0).count();
            if healthy_count > relay_budget {
                // Keep best-latency relay + rotate remaining slots fairly across the rest.
                chosen_relays.push(tier_relay[0].0);
                let tail_len = healthy_count - 1;
                let offset = st.rotation_cursor % tail_len;
                for i in 0..(relay_budget - 1) {
                    let idx = 1 + ((offset + i) % tail_len);
                    chosen_relays.push(tier_relay[idx].0);
                }
            } else {
                for r in tier_relay.iter().take(relay_budget) {
                    chosen_relays.push(r.0);
                }
            }
        }

        // Fair anti-starvation sort for idle peers: oldest unprobed first.
        tier_idle.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| b.2.cmp(&a.2)));
        let chosen_idle: Vec<PeerId> = tier_idle.iter().take(idle_budget).map(|x| x.0).collect();

        st.rotation_cursor = st.rotation_cursor.wrapping_add(1);
        for &pid in chosen_relays.iter().chain(chosen_idle.iter()) {
            st.last_probed_at.insert(pid, now);
        }

        let mut selected = tier_primary;
        selected.extend(chosen_relays);
        selected.extend(chosen_idle);
        selected
    }

    pub async fn send_msg_by_ip(
        &self,
        mut msg: ZCPacket,
        ip_addr: IpAddr,
        not_send_to_self: bool,
    ) -> Result<(), Error> {
        tracing::trace!(
            "do send_msg in peer manager, msg: {:?}, ip_addr: {}",
            msg,
            ip_addr
        );

        msg.fill_peer_manager_hdr(
            self.my_peer_id,
            0,
            tunnel::packet_def::PacketType::Data as u8,
        );
        let pre_pipeline_payload_len = msg.payload_len() as u64;
        self.run_nic_packet_process_pipeline(&mut msg).await;
        let cur_to_peer_id = msg.peer_manager_header().unwrap().to_peer_id.into();
        if cur_to_peer_id != 0 {
            let is_game_data = msg
                .peer_manager_header()
                .is_some_and(|h| h.packet_type == tunnel::packet_def::PacketType::Data as u8);
            return match Self::send_msg_internal(
                &self.peers,
                &self.foreign_network_client,
                &self.global_ctx,
                msg,
                cur_to_peer_id,
            )
            .await
            {
                Ok(sent_info) => {
                    self.record_local_tx_success(
                        pre_pipeline_payload_len,
                        0,
                        0,
                        None,
                        &sent_info,
                        is_game_data,
                    );
                    Ok(())
                }
                Err(e) => {
                    self.self_tx_counters.send_failed_packets.inc();
                    Err(e)
                }
            };
        }

        let (dst_peers, is_exit_node) = match ip_addr {
            IpAddr::V4(ipv4_addr) => self.get_msg_dst_peer_ipv4(&ipv4_addr).await,
            IpAddr::V6(ipv6_addr) => self.get_msg_dst_peer_ipv6(&ipv6_addr).await,
        };

        if dst_peers.is_empty() {
            tracing::info!("no peer id for ip: {}", ip_addr);
            return Ok(());
        }

        let raw_len = msg.buf_len() as u64;
        let payload_len = msg.payload_len() as u64;

        let is_latency_first = self.global_ctx.latency_first();
        msg.mut_peer_manager_header()
            .unwrap()
            .set_latency_first(is_latency_first)
            .set_exit_node(is_exit_node);

        let mut errs: Vec<Error> = vec![];
        let mut msg = Some(msg);
        let total_dst_peers = dst_peers.len();
        for (i, peer_id) in dst_peers.iter().enumerate() {
            if let Err(e) = self.check_p2p_only_before_send(*peer_id).await {
                self.self_tx_counters.send_failed_packets.inc();
                errs.push(e);
                continue;
            }

            let mut msg = if i == total_dst_peers - 1 {
                msg.take().unwrap()
            } else {
                msg.clone().unwrap()
            };

            let hdr = msg.mut_peer_manager_header().unwrap();
            hdr.to_peer_id.set(*peer_id);

            #[cfg(not(target_env = "ohos"))]
            {
                if not_send_to_self && *peer_id == self.my_peer_id {
                    // the packet may be sent to vpn portal, so we just set flags instead of drop it
                    hdr.set_not_send_to_tun(true);
                    hdr.set_no_proxy(true);
                }
            }

            let compress_outcome = match self.try_compress_encrypt_and_seal(&mut msg, *peer_id).await {
                Ok(outcome) => outcome,
                Err(e) => {
                    self.self_tx_counters.send_failed_packets.inc();
                    errs.push(e);
                    continue;
                }
            };
            let compressed_len = msg.buf_len() as u64;
            self.active_data_peers.insert(*peer_id, Instant::now());

            match Self::send_msg_internal(
                &self.peers,
                &self.foreign_network_client,
                &self.global_ctx,
                msg,
                *peer_id,
            )
            .await
            {
                Ok(sent_info) => {
                    self.record_local_tx_success(
                        payload_len,
                        raw_len,
                        compressed_len,
                        Some(compress_outcome),
                        &sent_info,
                        true,
                    );
                }
                Err(e) => {
                    self.self_tx_counters.send_failed_packets.inc();
                    errs.push(e);
                }
            }
        }

        tracing::trace!(?dst_peers, "do send_msg in peer manager done");

        if errs.is_empty() {
            Ok(())
        } else {
            tracing::error!(?errs, "send_msg has error");
            Err(anyhow::anyhow!("send_msg has error: {:?}", errs).into())
        }
    }

    async fn run_clean_peer_without_conn_routine(&self) {
        let peer_map = self.peers.clone();
        self.tasks.lock().await.spawn(async move {
            loop {
                peer_map.clean_peer_without_conn().await;
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
        });
    }

    async fn run_foriegn_network(&self) {
        self.peer_rpc_tspt
            .foreign_peers
            .lock()
            .await
            .replace(Arc::downgrade(&self.foreign_network_client));

        self.foreign_network_client.run().await;
    }

    pub async fn run(&self) -> Result<(), Error> {
        match &self.route_algo_inst {
            RouteAlgoInst::Ospf(route) => self.add_route(route.clone()).await,
            RouteAlgoInst::None => {}
        };

        self.init_packet_process_pipeline().await;
        self.peer_rpc_mgr.run();
        self.e2e_sessions.register_rpc_service();
        self.run_e2e_session_cleanup_routine().await;
        self.run_relay_pacer_routine().await;

        self.start_peer_recv().await;
        self.run_clean_peer_without_conn_routine().await;

        self.run_foriegn_network().await;

        Ok(())
    }

    async fn run_relay_pacer_routine(&self) {
        let relay_scheduler = self.relay_scheduler.clone();
        let peers = self.peers.clone();
        let foreign_client = self.foreign_network_client.clone();
        let global_ctx = self.global_ctx.clone();
        let stats_mgr = global_ctx.stats_manager().clone();
        let label_set =
            LabelSet::new().with_label_type(LabelType::NetworkName(global_ctx.get_network_name()));
        let forward_tx_bytes =
            stats_mgr.get_counter(MetricName::TrafficBytesForwarded, label_set.clone());
        let forward_tx_packets =
            stats_mgr.get_counter(MetricName::TrafficPacketsForwarded, label_set.clone());
        let send_failed_packets =
            stats_mgr.get_counter(MetricName::TrafficPacketsSendFailed, label_set);

        self.tasks.lock().await.spawn(async move {
            let mut last_penalty_push = Instant::now();
            loop {
                let (ready, next_delay) =
                    relay_scheduler.poll_ready(16, |dst| peers.is_peer_congested(dst));
                let ready_len = ready.len();
                for (idx, queued) in ready.into_iter().enumerate() {
                    if !relay_scheduler.is_authorized() {
                        let remaining = (ready_len - idx) as u64;
                        relay_scheduler.record_revoked_drops(remaining);
                        break;
                    }
                    let ret = Self::send_msg_internal(
                        &peers,
                        &foreign_client,
                        &global_ctx,
                        queued.packet,
                        queued.to_peer_id,
                    )
                    .await;
                    if let Ok(sent_info) = ret {
                        forward_tx_bytes.add(sent_info.encapsulated_bytes);
                        forward_tx_packets.inc();
                        relay_scheduler.record_send_result(true);
                    } else {
                        send_failed_packets.inc();
                        relay_scheduler.record_send_result(false);
                        tracing::debug!(
                            ?ret,
                            from = ?queued.from_peer_id,
                            to = ?queued.to_peer_id,
                            "paced relay forward error"
                        );
                    }
                }

                let penalty = relay_scheduler.load_penalty_ms();
                if global_ctx.set_relay_load_penalty_ms(penalty)
                    && last_penalty_push.elapsed() >= std::time::Duration::from_secs(2)
                {
                    last_penalty_push = Instant::now();
                    global_ctx.issue_event(GlobalCtxEvent::ConfigPatched(Default::default()));
                }

                // Yield between batches so local game traffic tasks never starve.
                tokio::task::yield_now().await;

                match next_delay {
                    Some(delay) => {
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            _ = relay_scheduler.wait_for_work() => {}
                        }
                    }
                    None => {
                        relay_scheduler.wait_for_work().await;
                    }
                }
            }
        });
    }

    pub fn set_relay_policy(
        &self,
        authorized: Option<bool>,
        room_name: Option<&str>,
        rate_limit_bps: Option<u64>,
    ) -> Result<instance::RelayStatusResponse, Error> {
        let (effective_auth, epoch) = self
            .relay_scheduler
            .set_policy(authorized, room_name, rate_limit_bps)
            .map_err(|msg| anyhow::anyhow!(msg))?;
        let mut flags = self.global_ctx.get_feature_flags();
        flags.deny_relay_data = !effective_auth;
        let in_whitelist = self
            .global_ctx
            .check_network_in_whitelist(&self.global_ctx.get_network_name())
            .is_ok();
        flags.avoid_relay_data = !effective_auth || !in_whitelist;
        self.global_ctx.set_feature_flags(flags);
        self.global_ctx.set_relay_auth_attestation(Some(
            self.e2e_sessions
                .sign_relay_attestation(effective_auth, epoch),
        ));
        if !effective_auth {
            self.global_ctx.set_relay_load_penalty_ms(0);
        }
        // Wake OSPF route sync immediately so peers drop or adopt this relay
        // without waiting for the periodic tick.
        self.global_ctx
            .issue_event(GlobalCtxEvent::ConfigPatched(Default::default()));
        tracing::info!(
            authorized = effective_auth,
            epoch,
            room = %self.global_ctx.get_network_name(),
            "terracotta relay policy updated"
        );
        Ok(self.get_relay_status())
    }

    pub fn get_relay_status(&self) -> instance::RelayStatusResponse {
        self.relay_scheduler
            .status(self.e2e_sessions.local_identity_fingerprint())
    }

    pub fn get_e2e_status(&self) -> instance::GetE2eStatusResponse {
        self.e2e_sessions.get_e2e_status()
    }

    pub fn reset_e2e_trust(
        &self,
        peer_id: Option<PeerId>,
        endpoint_hint: Option<&str>,
        clear_room: bool,
    ) -> instance::ResetE2eTrustResponse {
        self.e2e_sessions
            .reset_trust(peer_id, endpoint_hint, clear_room)
    }

    pub fn set_egress_interface(
        &self,
        interface_name: Option<&str>,
        room_name: Option<&str>,
    ) -> Result<instance::EgressInterfaceResponse, Error> {
        let current_room = self.global_ctx.get_network_name();
        if let Some(target_room) = room_name.filter(|s| !s.is_empty()) {
            if target_room != current_room {
                return Err(anyhow::anyhow!(
                    "egress update room '{}' does not match active room '{}'",
                    target_room,
                    current_room
                )
                .into());
            }
        }
        let target_iface = interface_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        match self.global_ctx.set_egress_bind_interface(target_iface.clone()) {
            Ok(epoch) => {
                tracing::info!(
                    interface = ?target_iface,
                    epoch,
                    room = %current_room,
                    "runtime egress bind interface updated"
                );
                Ok(instance::EgressInterfaceResponse {
                    interface_name: target_iface.unwrap_or_default(),
                    room_name: current_room,
                    network_epoch: epoch,
                    ok: true,
                    error: String::new(),
                })
            }
            Err(err) => Ok(instance::EgressInterfaceResponse {
                interface_name: self.global_ctx.egress_bind_interface().unwrap_or_default(),
                room_name: current_room,
                network_epoch: self.global_ctx.network_epoch(),
                ok: false,
                error: err,
            }),
        }
    }

    pub fn get_egress_interface(&self) -> instance::EgressInterfaceResponse {
        instance::EgressInterfaceResponse {
            interface_name: self.global_ctx.egress_bind_interface().unwrap_or_default(),
            room_name: self.global_ctx.get_network_name(),
            network_epoch: self.global_ctx.network_epoch(),
            ok: true,
            error: String::new(),
        }
    }

    async fn run_e2e_session_cleanup_routine(&self) {
        let e2e_sessions = self.e2e_sessions.clone();
        let peers = self.peers.clone();
        let mut event_receiver = self.global_ctx.subscribe();
        self.tasks.lock().await.spawn(async move {
            let sync_endpoints = |routes: &[instance::Route]| {
                for route in routes {
                    if let Some(addr) = route.ipv4_addr.and_then(|net| net.address) {
                        let ip: Ipv4Addr = addr.into();
                        // Only persist endpoint-IP trust for the static room host (.1);
                        // DHCP guest pool addresses (.2+) can be legitimately reassigned.
                        if ip.octets()[3] == 1 {
                            e2e_sessions.record_peer_endpoint(route.peer_id, ip.to_string());
                        }
                    }
                }
            };
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
            loop {
                tokio::select! {
                    ev = event_receiver.recv() => match ev {
                        Ok(GlobalCtxEvent::PeerRemoved(peer_id)) => {
                            e2e_sessions.on_peer_disconnected(peer_id);
                        }
                        Ok(GlobalCtxEvent::PeerAdded(_)) | Ok(GlobalCtxEvent::PeerConnAdded(_)) => {
                            let route_infos = peers.list_route_infos().await;
                            sync_endpoints(&route_infos);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            let route_infos = peers.list_route_infos().await;
                            sync_endpoints(&route_infos);
                            let mut live: std::collections::HashSet<_> = peers
                                .list_routes()
                                .await
                                .iter()
                                .map(|entry| *entry.key())
                                .collect();
                            live.extend(peers.list_peers().await);
                            e2e_sessions.retain_live_peers(&live);
                            tracing::warn!(skipped, "e2e cleanup reconciled after missed peer events");
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        _ => continue,
                    },
                    _ = ticker.tick() => {
                        let route_infos = peers.list_route_infos().await;
                        sync_endpoints(&route_infos);
                    }
                }
            }
        });
    }

    pub fn get_peer_map(&self) -> Arc<PeerMap> {
        self.peers.clone()
    }

    pub fn get_peer_rpc_mgr(&self) -> Arc<PeerRpcManager> {
        self.peer_rpc_mgr.clone()
    }

    pub fn my_node_id(&self) -> uuid::Uuid {
        self.global_ctx.get_id()
    }

    pub fn my_peer_id(&self) -> PeerId {
        self.my_peer_id
    }

    pub fn get_global_ctx(&self) -> ArcGlobalCtx {
        self.global_ctx.clone()
    }

    pub fn get_global_ctx_ref(&self) -> &ArcGlobalCtx {
        &self.global_ctx
    }

    pub fn get_nic_channel(&self) -> PacketRecvChan {
        self.nic_channel.clone()
    }

    pub fn get_foreign_network_manager(&self) -> Arc<ForeignNetworkManager> {
        self.foreign_network_manager.clone()
    }

    pub fn get_foreign_network_client(&self) -> Arc<ForeignNetworkClient> {
        self.foreign_network_client.clone()
    }

    pub async fn get_my_info(&self) -> instance::NodeInfo {
        instance::NodeInfo {
            peer_id: self.my_peer_id,
            ipv4_addr: self
                .global_ctx
                .get_ipv4()
                .map(|x| x.to_string())
                .unwrap_or_default(),
            proxy_cidrs: self
                .global_ctx
                .config
                .get_proxy_cidrs()
                .into_iter()
                .map(|x| {
                    if x.mapped_cidr.is_none() {
                        x.cidr.to_string()
                    } else {
                        format!("{}->{}", x.cidr, x.mapped_cidr.unwrap())
                    }
                })
                .collect(),
            hostname: self.global_ctx.get_hostname(),
            stun_info: Some(self.global_ctx.get_stun_info_collector().get_stun_info()),
            inst_id: self.global_ctx.get_id().to_string(),
            listeners: self
                .global_ctx
                .get_running_listeners()
                .iter()
                .map(|x| x.to_string())
                .collect(),
            config: self.global_ctx.config.dump(),
            version: EASYTIER_VERSION.to_string(),
            feature_flag: Some(self.global_ctx.get_feature_flags()),
            ip_list: Some(self.global_ctx.get_ip_collector().collect_ip_addrs().await),
        }
    }

    pub async fn wait(&self) {
        while !self.tasks.lock().await.is_empty() {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    pub async fn clear_resources(&self) {
        let mut peer_pipeline = self.peer_packet_process_pipeline.write().await;
        peer_pipeline.clear();
        let mut nic_pipeline = self.nic_packet_process_pipeline.write().await;
        nic_pipeline.clear();

        self.peer_rpc_mgr.rpc_server().registry().unregister_all();
    }

    pub async fn close_peer_conn(
        &self,
        peer_id: PeerId,
        conn_id: &PeerConnId,
    ) -> Result<(), Error> {
        let ret = self.peers.close_peer_conn(peer_id, conn_id).await;
        tracing::info!("close_peer_conn in peer map: {:?}", ret);
        if ret.is_ok() || !matches!(ret.as_ref().unwrap_err(), Error::NotFound) {
            return ret;
        }

        let ret = self
            .foreign_network_client
            .get_peer_map()
            .close_peer_conn(peer_id, conn_id)
            .await;
        tracing::info!("close_peer_conn in foreign network client: {:?}", ret);
        if ret.is_ok() || !matches!(ret.as_ref().unwrap_err(), Error::NotFound) {
            return ret;
        }

        let ret = self
            .foreign_network_manager
            .close_peer_conn(peer_id, conn_id)
            .await;
        tracing::info!("close_peer_conn in foreign network manager done: {:?}", ret);
        ret
    }

    pub async fn check_allow_kcp_to_dst(&self, dst_ip: &IpAddr) -> bool {
        let route = self.get_route();
        let Some(dst_peer_id) = route.get_peer_id_by_ip(dst_ip).await else {
            return false;
        };
        let Some(peer_info) = route.get_peer_info(dst_peer_id).await else {
            return false;
        };

        // check dst allow kcp input
        if !peer_info.feature_flag.map(|x| x.kcp_input).unwrap_or(false) {
            return false;
        }

        let next_hop_policy = Self::get_next_hop_policy(self.global_ctx.get_flags().latency_first);
        // check relay node allow relay kcp.
        let Some(next_hop_id) = route
            .get_next_hop_with_policy(dst_peer_id, next_hop_policy)
            .await
        else {
            return false;
        };

        if next_hop_id == dst_peer_id {
            // dst p2p, no need to relay
            return true;
        }

        let Some(next_hop_info) = route.get_peer_info(next_hop_id).await else {
            return false;
        };

        // check next hop allow kcp relay
        if next_hop_info
            .feature_flag
            .map(|x| x.no_relay_kcp)
            .unwrap_or(false)
        {
            return false;
        }

        true
    }

    pub async fn update_exit_nodes(&self) {
        let exit_nodes = self.global_ctx.config.get_exit_nodes();
        *self.exit_nodes.write().await = exit_nodes;
    }
}

#[cfg(test)]
mod tests {

    use std::{fmt::Debug, sync::Arc, time::Duration};

    use crate::{
        common::{
            config::{gen_default_flags, ConfigLoader, TomlConfigLoader, Flags},
            global_ctx::{tests::get_mock_global_ctx, GlobalCtx},
        },
        connector::{
            create_connector_by_url, direct::PeerManagerForDirectConnector,
            udp_hole_punch::tests::create_mock_peer_manager_with_mock_stun,
        },
        instance::listeners::get_listener_by_url,
        peers::{
            create_packet_recv_chan,
            peer_manager::RouteAlgoType,
            peer_rpc::tests::register_service,
            route_trait::NextHopPolicy,
            tests::{
                connect_peer_manager, create_mock_peer_manager_with_name, wait_route_appear,
                wait_route_appear_with_cost,
            },
        },
        proto::common::{CompressionAlgoPb, NatType, PeerFeatureFlag},
        tunnel::{
            common::tests::wait_for_condition,
            filter::{tests::DropSendTunnelFilter, TunnelWithFilter},
            ring::create_ring_tunnel_pair,
            TunnelConnector, TunnelListener,
        },
    };

    use super::PeerManager;

    #[tokio::test]
    async fn drop_peer_manager() {
        let peer_mgr_a = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let peer_mgr_b = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let peer_mgr_c = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        connect_peer_manager(peer_mgr_a.clone(), peer_mgr_b.clone()).await;
        connect_peer_manager(peer_mgr_b.clone(), peer_mgr_c.clone()).await;
        connect_peer_manager(peer_mgr_a.clone(), peer_mgr_c.clone()).await;

        wait_route_appear(peer_mgr_a.clone(), peer_mgr_b.clone())
            .await
            .unwrap();
        wait_route_appear(peer_mgr_a.clone(), peer_mgr_c.clone())
            .await
            .unwrap();

        // wait mgr_a have 2 peers
        wait_for_condition(
            || async { peer_mgr_a.get_peer_map().list_peers_with_conn().await.len() == 2 },
            std::time::Duration::from_secs(5),
        )
        .await;

        drop(peer_mgr_b);

        wait_for_condition(
            || async { peer_mgr_a.get_peer_map().list_peers_with_conn().await.len() == 1 },
            std::time::Duration::from_secs(5),
        )
        .await;
    }

    async fn connect_peer_manager_with<C: TunnelConnector + Debug + 'static, L: TunnelListener>(
        client_mgr: Arc<PeerManager>,
        server_mgr: &Arc<PeerManager>,
        mut client: C,
        server: &mut L,
    ) {
        server.listen().await.unwrap();

        tokio::spawn(async move {
            client.set_bind_addrs(vec![]);
            client_mgr.try_direct_connect(client).await.unwrap();
        });

        server_mgr
            .add_client_tunnel(server.accept().await.unwrap(), false)
            .await
            .unwrap();
    }

    #[rstest::rstest]
    #[tokio::test]
    #[serial_test::serial(forward_packet_test)]
    async fn forward_packet(
        #[values("tcp", "udp", "wg", "quic")] proto1: &str,
        #[values("tcp", "udp", "wg", "quic")] proto2: &str,
    ) {
        use crate::proto::{
            rpc_impl::RpcController,
            tests::{GreetingClientFactory, SayHelloRequest},
        };

        let peer_mgr_a = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        register_service(&peer_mgr_a.peer_rpc_mgr, "", 0, "hello a");

        let peer_mgr_b = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;

        let peer_mgr_c = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        register_service(&peer_mgr_c.peer_rpc_mgr, "", 0, "hello c");

        let mut listener1 = get_listener_by_url(
            &format!("{}://0.0.0.0:31013", proto1).parse().unwrap(),
            peer_mgr_b.get_global_ctx(),
        )
        .unwrap();
        let connector1 = create_connector_by_url(
            format!("{}://127.0.0.1:31013", proto1).as_str(),
            &peer_mgr_a.get_global_ctx(),
            crate::tunnel::IpVersion::Both,
        )
        .await
        .unwrap();
        connect_peer_manager_with(peer_mgr_a.clone(), &peer_mgr_b, connector1, &mut listener1)
            .await;

        wait_route_appear(peer_mgr_a.clone(), peer_mgr_b.clone())
            .await
            .unwrap();

        let mut listener2 = get_listener_by_url(
            &format!("{}://0.0.0.0:31014", proto2).parse().unwrap(),
            peer_mgr_c.get_global_ctx(),
        )
        .unwrap();
        let connector2 = create_connector_by_url(
            format!("{}://127.0.0.1:31014", proto2).as_str(),
            &peer_mgr_b.get_global_ctx(),
            crate::tunnel::IpVersion::Both,
        )
        .await
        .unwrap();
        connect_peer_manager_with(peer_mgr_b.clone(), &peer_mgr_c, connector2, &mut listener2)
            .await;

        wait_route_appear(peer_mgr_a.clone(), peer_mgr_c.clone())
            .await
            .unwrap();

        let stub = peer_mgr_a
            .peer_rpc_mgr
            .rpc_client()
            .scoped_client::<GreetingClientFactory<RpcController>>(
                peer_mgr_a.my_peer_id,
                peer_mgr_c.my_peer_id,
                "".to_string(),
            );

        let ret = stub
            .say_hello(
                RpcController::default(),
                SayHelloRequest {
                    name: "abc".to_string(),
                },
            )
            .await
            .unwrap();

        assert_eq!(ret.greeting, "hello c abc!");
    }

    #[tokio::test]
    async fn communicate_between_enc_and_non_enc() {
        let create_mgr = |enable_encryption| async move {
            let (s, _r) = create_packet_recv_chan();
            let mock_global_ctx = get_mock_global_ctx();
            mock_global_ctx.config.set_flags(Flags {
                enable_encryption,
                data_compress_algo: CompressionAlgoPb::Zstd.into(),
                ..Default::default()
            });
            let peer_mgr = Arc::new(PeerManager::new(RouteAlgoType::Ospf, mock_global_ctx, s));
            peer_mgr.run().await.unwrap();
            peer_mgr
        };

        let peer_mgr_a = create_mgr(true).await;
        let peer_mgr_b = create_mgr(false).await;

        connect_peer_manager(peer_mgr_a.clone(), peer_mgr_b.clone()).await;

        // wait 5sec should not crash.
        tokio::time::sleep(Duration::from_secs(5)).await;

        // both mgr should alive
        let mgr_c = create_mgr(true).await;
        connect_peer_manager(peer_mgr_a.clone(), mgr_c.clone()).await;
        wait_route_appear(mgr_c, peer_mgr_a).await.unwrap();

        let mgr_d = create_mgr(false).await;
        connect_peer_manager(peer_mgr_b.clone(), mgr_d.clone()).await;
        wait_route_appear(mgr_d, peer_mgr_b).await.unwrap();
    }

    #[tokio::test]
    async fn test_avoid_relay_data() {
        // a->b->c
        // a->d->e->c
        let peer_mgr_a = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let peer_mgr_b = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let peer_mgr_c = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let peer_mgr_d = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let peer_mgr_e = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;

        println!("peer_mgr_a: {}", peer_mgr_a.my_peer_id);
        println!("peer_mgr_b: {}", peer_mgr_b.my_peer_id);
        println!("peer_mgr_c: {}", peer_mgr_c.my_peer_id);
        println!("peer_mgr_d: {}", peer_mgr_d.my_peer_id);
        println!("peer_mgr_e: {}", peer_mgr_e.my_peer_id);

        connect_peer_manager(peer_mgr_a.clone(), peer_mgr_b.clone()).await;
        connect_peer_manager(peer_mgr_b.clone(), peer_mgr_c.clone()).await;

        connect_peer_manager(peer_mgr_a.clone(), peer_mgr_d.clone()).await;
        connect_peer_manager(peer_mgr_d.clone(), peer_mgr_e.clone()).await;
        connect_peer_manager(peer_mgr_e.clone(), peer_mgr_c.clone()).await;

        // when b's avoid_relay_data is false, a->c should route through b and cost is 2
        wait_route_appear_with_cost(peer_mgr_a.clone(), peer_mgr_c.my_peer_id, Some(2))
            .await
            .unwrap();
        let ret = peer_mgr_a
            .get_route()
            .get_next_hop_with_policy(peer_mgr_c.my_peer_id, NextHopPolicy::LeastCost)
            .await;
        assert_eq!(ret, Some(peer_mgr_b.my_peer_id));

        // when b's avoid_relay_data is true, a->c should route through d and e, cost is 3
        peer_mgr_b
            .get_global_ctx()
            .set_feature_flags(PeerFeatureFlag {
                avoid_relay_data: true,
                ..Default::default()
            });
        tokio::time::sleep(Duration::from_secs(2)).await;
        if wait_route_appear_with_cost(peer_mgr_a.clone(), peer_mgr_c.my_peer_id, Some(3))
            .await
            .is_err()
        {
            panic!(
                "route not appear, a route table: {}, table: {:#?}",
                peer_mgr_a.get_route().dump().await,
                peer_mgr_a.get_route().list_routes().await
            )
        }

        let ret = peer_mgr_a
            .get_route()
            .get_next_hop_with_policy(peer_mgr_c.my_peer_id, NextHopPolicy::LeastCost)
            .await;
        assert_eq!(ret, Some(peer_mgr_d.my_peer_id));

        println!("route table: {:#?}", peer_mgr_a.list_routes().await);

        // drop e, path should go back to through b
        drop(peer_mgr_e);
        wait_route_appear_with_cost(peer_mgr_a.clone(), peer_mgr_c.my_peer_id, Some(2))
            .await
            .unwrap();
        let ret = peer_mgr_a
            .get_route()
            .get_next_hop_with_policy(peer_mgr_c.my_peer_id, NextHopPolicy::LeastCost)
            .await;
        assert_eq!(ret, Some(peer_mgr_b.my_peer_id));
    }

    #[tokio::test]
    async fn test_client_inbound_blackhole() {
        let peer_mgr_a = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let peer_mgr_b = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;

        // a is client, b is server

        let (a_ring, b_ring) = create_ring_tunnel_pair();
        let a_ring = Box::new(TunnelWithFilter::new(
            a_ring,
            DropSendTunnelFilter::new(2, 50000),
        ));

        let a_mgr_copy = peer_mgr_a.clone();
        tokio::spawn(async move {
            a_mgr_copy.add_client_tunnel(a_ring, false).await.unwrap();
        });
        let b_mgr_copy = peer_mgr_b.clone();
        tokio::spawn(async move {
            b_mgr_copy.add_tunnel_as_server(b_ring, true).await.unwrap();
        });

        wait_for_condition(
            || async {
                let peers = peer_mgr_a.list_peers().await;
                peers.is_empty()
            },
            Duration::from_secs(10),
        )
        .await;
    }

    #[tokio::test]
    async fn close_conn_in_peer_map() {
        let peer_mgr_a = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let peer_mgr_b = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        connect_peer_manager(peer_mgr_a.clone(), peer_mgr_b.clone()).await;
        wait_route_appear(peer_mgr_a.clone(), peer_mgr_b.clone())
            .await
            .unwrap();

        let conns = peer_mgr_a
            .get_peer_map()
            .list_peer_conns(peer_mgr_b.my_peer_id)
            .await;
        assert!(conns.is_some());
        let conn_info = conns.as_ref().unwrap().first().unwrap();

        peer_mgr_a
            .close_peer_conn(peer_mgr_b.my_peer_id, &conn_info.conn_id.parse().unwrap())
            .await
            .unwrap();

        wait_for_condition(
            || async {
                let peers = peer_mgr_a.list_peers().await;
                peers.is_empty()
            },
            Duration::from_secs(10),
        )
        .await;
        // a is client, b is server
    }

    #[tokio::test]
    async fn close_conn_in_foreign_network_client() {
        let peer_mgr_server = create_mock_peer_manager_with_name("server".to_string()).await;
        let peer_mgr_client = create_mock_peer_manager_with_name("client".to_string()).await;
        connect_peer_manager(peer_mgr_client.clone(), peer_mgr_server.clone()).await;
        wait_for_condition(
            || async {
                peer_mgr_client
                    .get_foreign_network_client()
                    .list_public_peers()
                    .await
                    .len()
                    == 1
            },
            Duration::from_secs(3),
        )
        .await;

        let peer_id = peer_mgr_client
            .foreign_network_client
            .list_public_peers()
            .await[0];
        let conns = peer_mgr_client
            .foreign_network_client
            .get_peer_map()
            .list_peer_conns(peer_id)
            .await;
        assert!(conns.is_some());
        let conn_info = conns.as_ref().unwrap().first().unwrap();
        peer_mgr_client
            .close_peer_conn(peer_id, &conn_info.conn_id.parse().unwrap())
            .await
            .unwrap();

        wait_for_condition(
            || async {
                peer_mgr_client
                    .get_foreign_network_client()
                    .list_public_peers()
                    .await
                    .is_empty()
            },
            Duration::from_secs(10),
        )
        .await;
    }

    #[tokio::test]
    async fn close_conn_in_foreign_network_manager() {
        let peer_mgr_server = create_mock_peer_manager_with_name("server".to_string()).await;
        let peer_mgr_client = create_mock_peer_manager_with_name("client".to_string()).await;
        connect_peer_manager(peer_mgr_client.clone(), peer_mgr_server.clone()).await;
        wait_for_condition(
            || async {
                peer_mgr_client
                    .get_foreign_network_client()
                    .list_public_peers()
                    .await
                    .len()
                    == 1
            },
            Duration::from_secs(3),
        )
        .await;

        let conns = peer_mgr_server
            .foreign_network_manager
            .list_foreign_networks()
            .await;
        let client_info = conns.foreign_networks["client"].peers[0].clone();
        let conn_info = client_info.conns[0].clone();
        peer_mgr_server
            .close_peer_conn(client_info.peer_id, &conn_info.conn_id.parse().unwrap())
            .await
            .unwrap();

        wait_for_condition(
            || async {
                peer_mgr_client
                    .get_foreign_network_client()
                    .list_public_peers()
                    .await
                    .is_empty()
            },
            Duration::from_secs(10),
        )
        .await;
    }

    #[tokio::test]
    async fn unauthorized_relay_blocks_transit_and_revocation_migrates_to_authorized_relay() {
        // Topology: A -- C (relay 1) -- B, and A -- D (relay 2) -- B.
        // All nodes enable strict mutual-aid relay auth.
        let a = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let b = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let c = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let d = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        for node in [&a, &b, &c, &d] {
            node.get_global_ctx().set_strict_relay_auth(true);
            node.set_relay_policy(Some(false), None, None).unwrap();
        }
        connect_peer_manager(a.clone(), c.clone()).await;
        connect_peer_manager(c.clone(), b.clone()).await;
        tokio::time::sleep(Duration::from_millis(600)).await;

        // C is NOT authorized: A and B must NOT learn a transit route via C,
        // while C still sees both A and B directly.
        assert!(a.get_route().get_next_hop(b.my_peer_id()).await.is_none());
        assert!(c.get_route().get_next_hop(a.my_peer_id()).await.is_some());
        assert!(c.get_route().get_next_hop(b.my_peer_id()).await.is_some());

        // Authorizing C in the matching room immediately opens A <-> C <-> B.
        let room = c.get_global_ctx().get_network_name();
        c.set_relay_policy(Some(true), Some(&room), None).unwrap();
        wait_route_appear_with_cost(a.clone(), b.my_peer_id(), Some(2))
            .await
            .unwrap();
        assert_eq!(
            a.get_route().get_next_hop(b.my_peer_id()).await,
            Some(c.my_peer_id())
        );

        // Connect authorized backup relay D, then revoke C: route must migrate
        // from C to D cleanly while C keeps its own direct links.
        d.set_relay_policy(Some(true), Some(&room), None).unwrap();
        connect_peer_manager(a.clone(), d.clone()).await;
        connect_peer_manager(d.clone(), b.clone()).await;
        tokio::time::sleep(Duration::from_millis(500)).await;

        c.set_relay_policy(Some(false), Some(&room), None).unwrap();
        let migrated = tokio::time::timeout(Duration::from_secs(6), async {
            while a.get_route().get_next_hop(b.my_peer_id()).await != Some(d.my_peer_id()) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await;
        if migrated.is_err() && a.get_route().get_next_hop(b.my_peer_id()).await != Some(d.my_peer_id()) {
            panic!("relay migration timed out (a={}, b={}, c={}, d={})\nA: {}\nD: {}",
                a.my_peer_id(), b.my_peer_id(), c.my_peer_id(), d.my_peer_id(),
                a.dump_route().await, d.dump_route().await);
        }
        assert!(c.get_route().get_next_hop(a.my_peer_id()).await.is_some());
        assert!(c.get_route().get_next_hop(b.my_peer_id()).await.is_some());
    }

    #[tokio::test]
    async fn p2p_only_refuses_to_host_a_foreign_room() {
        let mut flags = gen_default_flags();
        flags.p2p_only = true;
        let config = TomlConfigLoader::default();
        config.set_flags(flags);
        let (sender, _receiver) = create_packet_recv_chan();
        let server = Arc::new(PeerManager::new(RouteAlgoType::Ospf, Arc::new(GlobalCtx::new(config)), sender));
        server.run().await.unwrap();
        let client = create_mock_peer_manager_with_name("foreign-room".to_string()).await;
        let (client_tunnel, server_tunnel) = create_ring_tunnel_pair();
        let (client_result, server_result) = tokio::join!(
            client.add_client_tunnel(client_tunnel, true),
            server.add_tunnel_as_server(server_tunnel, true),
        );
        assert!(server_result.is_err());
        assert!(client_result.is_err());
        assert!(server.list_global_foreign_network().await.foreign_networks.is_empty());
    }

    #[tokio::test]
    async fn unestablished_e2e_never_falls_back_to_the_room_cipher() {
        use crate::tunnel::packet_def::{PacketType, ZCPacket};
        let peer = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let mut packet = ZCPacket::new_with_payload(b"game data");
        packet.fill_peer_manager_hdr(peer.my_peer_id(), peer.my_peer_id().wrapping_add(1), PacketType::KcpSrc as u8);
        assert!(peer.try_compress_encrypt_and_seal(&mut packet, peer.my_peer_id().wrapping_add(1)).await.is_err());
        assert!(!packet.peer_manager_header().unwrap().is_encrypted());
    }

    #[tokio::test]
    async fn p2p_only_still_delivers_through_a_routed_room_relay() {
        // a -> b -> c, c refuses peers without a direct conn (p2p_only).
        // The original check rejected traffic to a: no direct conn exists
        // across the relay, so KCP/proxy traffic died with RouteError. The
        // routed version accepts it — a is in c's room routing table — while
        // an unknown peer stays refused.
        let (s, _r) = create_packet_recv_chan();
        // p2p_only must be in the config BEFORE GlobalCtx::new: the ctx
        // caches the flag at construction and set_flags does not refresh the
        // cache, so a later set_flags(p2p_only) would leave the guard inert
        // and the test would pass vacuously. Flags start from
        // gen_default_flags(), not prost's Flags::default(): the prost
        // default would disable encryption (route-sync RPCs from the
        // encrypted a/b then fail to decrypt and c's routing view stays
        // empty) and empty the relay whitelist (flipping avoid_relay_data
        // on). Only p2p_only is the variable under test.
        let mut flags = gen_default_flags();
        flags.p2p_only = true;
        let config = TomlConfigLoader::default();
        config.set_flags(flags);
        let g = Arc::new(GlobalCtx::new(config));
        let peer_mgr_c = Arc::new(PeerManager::new(RouteAlgoType::Ospf, g, s));
        peer_mgr_c.run().await.unwrap();

        let peer_mgr_a = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let peer_mgr_b = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        connect_peer_manager(peer_mgr_a.clone(), peer_mgr_b.clone()).await;
        connect_peer_manager(peer_mgr_b.clone(), peer_mgr_c.clone()).await;
        wait_route_appear(peer_mgr_a.clone(), peer_mgr_c.clone())
            .await
            .unwrap();

        // routed destination: the p2p-only guard passes even though a has no
        // direct conn to c
        assert!(peer_mgr_c
            .check_p2p_only_before_send(peer_mgr_a.my_peer_id())
            .await
            .is_ok());

        // a peer with no route at all is still refused
        assert!(peer_mgr_c
            .check_p2p_only_before_send(0x7f000001)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn on_demand_20_player_topology_prioritizes_host_active_and_relay_candidates() {
        let pm = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let mut routes = Vec::new();
        let mut candidates = Vec::new();
        // Peer 100 = Host (10.144.144.1), 101..=104 = relay-capable guests, 105..=118 = 14 idle guests
        for id in 100u32..=118u32 {
            candidates.push(id);
            let mut r = crate::proto::api::instance::Route::default();
            r.peer_id = id;
            if id == 100 {
                r.hostname = "terralink-room-abc-12345".into();
            } else {
                r.hostname = format!("terralink-secure-guest-{id}");
                let mut ff = crate::proto::common::PeerFeatureFlag::default();
                ff.avoid_relay_data = id > 104;
                r.feature_flag = Some(ff);
            }
            routes.push(r);
        }
        // Mark peer 112 as actively exchanging game data
        pm.mark_peer_data_active(112);

        let selected = pm.prioritize_p2p_peers(candidates, &routes);
        assert!(selected.contains(&100));
        assert!(selected.contains(&112));
        assert!(selected.len() >= 5);
    }

    #[tokio::test]
    async fn topology_rotates_and_discovers_best_candidate_outside_initial_three() {
        let pm = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let mut routes = Vec::new();
        let mut candidates = Vec::new();
        for id in 100u32..=112u32 {
            candidates.push(id);
            let mut r = crate::proto::api::instance::Route::default();
            r.peer_id = id;
            r.hostname = if id == 100 {
                "terralink-room-rot-12345".into()
            } else {
                format!("guest-{id}")
            };
            let mut ff = crate::proto::common::PeerFeatureFlag::default();
            ff.avoid_relay_data = id > 106;
            ff.deny_relay_data = false;
            r.feature_flag = Some(ff);
            // Put the lowest-latency relay candidate at index 5 (peer 105, outside initial 3!)
            r.path_latency = if id == 105 { 12 } else { 80 + (id as i32 - 100) * 5 };
            routes.push(r);
        }

        // First selection must immediately discover best-latency peer 105 despite index > 3.
        let r1 = pm.prioritize_p2p_peers(candidates.clone(), &routes);
        assert!(r1.contains(&105), "best-latency relay candidate 105 must be selected");

        // Subsequent rotations must give every remaining relay candidate (101..=106) a turn.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..6 {
            for p in pm.prioritize_p2p_peers(candidates.clone(), &routes) {
                seen.insert(p);
            }
        }
        for relay_id in 101u32..=106u32 {
            assert!(seen.contains(&relay_id), "relay candidate {relay_id} starved across rounds");
        }
    }

    #[tokio::test]
    async fn topology_expands_immediately_when_initial_three_candidates_fail() {
        let pm = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let mut routes = Vec::new();
        let mut candidates = Vec::new();
        for id in 100u32..=112u32 {
            candidates.push(id);
            let mut r = crate::proto::api::instance::Route::default();
            r.peer_id = id;
            r.hostname = if id == 100 {
                "terralink-room-exp-12345".into()
            } else {
                format!("guest-{id}")
            };
            let mut ff = crate::proto::common::PeerFeatureFlag::default();
            ff.avoid_relay_data = id > 106;
            r.feature_flag = Some(ff);
            r.path_latency = 40;
            routes.push(r);
        }

        // Mark initial 3 relay candidates (101, 102, 103) as failed repeatedly.
        for bad in [101u32, 102, 103] {
            pm.record_p2p_probe_outcome(bad, false);
            pm.record_p2p_probe_outcome(bad, false);
        }

        let expanded = pm.prioritize_p2p_peers(candidates, &routes);
        // Healthy fallback candidates 104, 105, 106 MUST be promoted immediately.
        assert!(expanded.contains(&104));
        assert!(expanded.contains(&105));
        assert!(expanded.contains(&106));
    }

    #[tokio::test]
    async fn runtime_egress_update_rejects_missing_interface_and_clears_to_system() {
        let pm = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let epoch0 = pm.get_global_ctx().network_epoch();
        let room = pm.get_global_ctx().get_network_name();

        // Wrong room must be rejected.
        assert!(pm.set_egress_interface(Some("NonExistentNic"), Some("wrong-room")).is_err());

        // Missing interface must fail explicitly (ok == false) and NOT advance epoch or bind silently.
        let bad = pm.set_egress_interface(Some("TerraLink-NoSuchInterface-999"), Some(&room)).unwrap();
        assert!(!bad.ok);
        assert!(!bad.error.is_empty());
        assert_eq!(pm.get_global_ctx().network_epoch(), epoch0);

        // Clearing binding (FollowSystem / VPN respect) succeeds and bumps epoch.
        let cleared = pm.set_egress_interface(Some(""), Some(&room)).unwrap();
        assert!(cleared.ok);
        assert!(cleared.interface_name.is_empty());
        assert!(cleared.network_epoch > epoch0);
    }

    #[tokio::test]
    async fn send_path_stats_only_count_actual_dispatched_gateway_and_skip_failures() {
        let pm = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let mut pkt = crate::tunnel::packet_def::ZCPacket::new_with_payload(b"hello-stats");
        pkt.fill_peer_manager_hdr(
            pm.my_peer_id(),
            0xdead_beef,
            crate::tunnel::packet_def::PacketType::Data as u8,
        );
        // Unroutable peer fails -> must increment send_failed_packets and keep delivered bytes at 0.
        let before_direct = pm.self_tx_counters.direct_game_bytes.get();
        let before_app = pm.self_tx_counters.app_payload_tx_bytes.get();
        let before_failed = pm.self_tx_counters.send_failed_packets.get();
        assert!(pm.send_msg_for_proxy(pkt, 0xdead_beef).await.is_err());
        assert_eq!(pm.self_tx_counters.direct_game_bytes.get(), before_direct);
        assert_eq!(pm.self_tx_counters.app_payload_tx_bytes.get(), before_app);
        assert_eq!(pm.self_tx_counters.send_failed_packets.get(), before_failed + 1);
    }

    #[tokio::test]
    async fn send_by_ip_and_proxy_classify_direct_player_relay_and_public_relay_without_double_count() {
        // Topology: A -- B -- C (no direct A-C link).
        // B has IP 10.144.144.2 (direct from A); C has IP 10.144.144.3 (2 hops from A via B).
        let a = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let b = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let c = create_mock_peer_manager_with_mock_stun(NatType::Unknown).await;
        let b_ip = std::net::Ipv4Addr::new(10, 144, 144, 2);
        let c_ip = std::net::Ipv4Addr::new(10, 144, 144, 3);
        a.get_global_ctx().config.set_ipv4(Some(cidr::Ipv4Inet::new(std::net::Ipv4Addr::new(10, 144, 144, 1), 24).unwrap()));
        b.get_global_ctx().config.set_ipv4(Some(cidr::Ipv4Inet::new(b_ip, 24).unwrap()));
        c.get_global_ctx().config.set_ipv4(Some(cidr::Ipv4Inet::new(c_ip, 24).unwrap()));

        let room = b.get_global_ctx().get_network_name();
        b.set_relay_policy(Some(true), Some(&room), None).unwrap();
        connect_peer_manager(a.clone(), b.clone()).await;
        connect_peer_manager(b.clone(), c.clone()).await;
        wait_route_appear(a.clone(), b.clone()).await.unwrap();
        wait_route_appear_with_cost(a.clone(), c.my_peer_id(), Some(2))
            .await
            .unwrap();

        // Trigger and wait for E2E handshakes + IPv4 route propagation.
        wait_for_condition(
            || async {
                let mut d1 = crate::tunnel::packet_def::ZCPacket::new_with_payload(b"probe");
                d1.fill_peer_manager_hdr(a.my_peer_id(), b.my_peer_id(), crate::tunnel::packet_def::PacketType::Data as u8);
                let ok_b = a.e2e_sessions.seal_if_established(&mut d1, b.my_peer_id());
                let mut d2 = crate::tunnel::packet_def::ZCPacket::new_with_payload(b"probe");
                d2.fill_peer_manager_hdr(a.my_peer_id(), c.my_peer_id(), crate::tunnel::packet_def::PacketType::Data as u8);
                let ok_c = a.e2e_sessions.seal_if_established(&mut d2, c.my_peer_id());
                let (dst_b, _) = a.get_msg_dst_peer_ipv4(&b_ip).await;
                let (dst_c, _) = a.get_msg_dst_peer_ipv4(&c_ip).await;
                ok_b && ok_c && dst_b.contains(&b.my_peer_id()) && dst_c.contains(&c.my_peer_id())
            },
            Duration::from_secs(8),
        )
        .await;

        // 1. Direct path via `send_msg_by_ip` (native TCP path): must populate app_payload_tx & direct_game once.
        let p_direct = b"direct-native-tcp-payload-123456";
        let app0 = a.self_tx_counters.app_payload_tx_bytes.get();
        let dir0 = a.self_tx_counters.direct_game_bytes.get();
        let tx0 = a.self_tx_counters.self_tx_packets.get();
        let pkt1 = crate::tunnel::packet_def::ZCPacket::new_with_payload(p_direct);
        a.send_msg_by_ip(pkt1, std::net::IpAddr::V4(b_ip), false).await.unwrap();
        assert_eq!(a.self_tx_counters.app_payload_tx_bytes.get() - app0, p_direct.len() as u64);
        assert!(a.self_tx_counters.direct_game_bytes.get() > dir0);
        assert_eq!(a.self_tx_counters.self_tx_packets.get(), tx0 + 1, "must not double-count self_tx_packets");

        // 2. PlayerRelay path via `send_msg_by_ip` (A -> B -> C while B is NOT a trusted public server).
        let pr0 = a.self_tx_counters.player_relay_game_bytes.get();
        let pub0 = a.self_tx_counters.public_relay_game_bytes.get();
        let app1 = a.self_tx_counters.app_payload_tx_bytes.get();
        let p_relay = b"player-relay-native-payload-987654";
        let pkt2 = crate::tunnel::packet_def::ZCPacket::new_with_payload(p_relay);
        a.send_msg_by_ip(pkt2, std::net::IpAddr::V4(c_ip), false).await.unwrap();
        assert_eq!(a.self_tx_counters.app_payload_tx_bytes.get() - app1, p_relay.len() as u64);
        assert!(a.self_tx_counters.player_relay_game_bytes.get() > pr0);
        assert_eq!(a.self_tx_counters.public_relay_game_bytes.get(), pub0);

        // 3. PublicRelay path via `send_msg_for_proxy` (when gateway B is verified as trusted public server).
        let b_id = b.my_peer_id();
        a.get_global_ctx().set_trusted_public_server_verifier(Arc::new(move |pid| pid == b_id));
        let pr1 = a.self_tx_counters.player_relay_game_bytes.get();
        let pub1 = a.self_tx_counters.public_relay_game_bytes.get();
        let app2 = a.self_tx_counters.app_payload_tx_bytes.get();
        let p_pub = b"public-relay-proxy-payload-abcdef";
        let mut pkt3 = crate::tunnel::packet_def::ZCPacket::new_with_payload(p_pub);
        pkt3.fill_peer_manager_hdr(
            a.my_peer_id(),
            c.my_peer_id(),
            crate::tunnel::packet_def::PacketType::Data as u8,
        );
        a.send_msg_for_proxy(pkt3, c.my_peer_id()).await.unwrap();
        assert_eq!(a.self_tx_counters.app_payload_tx_bytes.get() - app2, p_pub.len() as u64);
        assert!(a.self_tx_counters.public_relay_game_bytes.get() > pub1);
        assert_eq!(a.self_tx_counters.player_relay_game_bytes.get(), pr1);
    }
}
