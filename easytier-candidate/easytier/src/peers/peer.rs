use std::{sync::{Arc, Mutex}, time::Instant};

use crossbeam::atomic::AtomicCell;
use dashmap::{DashMap, DashSet};

use tokio::{select, sync::mpsc};

use tracing::Instrument;

use super::{
    adaptive_paths::{self, Quality, Selection},
    peer_conn::{PeerConn, PeerConnId},
    PacketRecvChan,
};
use crate::{
    common::{
        error::Error,
        global_ctx::{ArcGlobalCtx, GlobalCtxEvent},
        PeerId,
    },
    tunnel::packet_def::ZCPacket,
};
use crate::{
    common::{scoped_task::ScopedTask, shrink_dashmap},
    proto::api::instance::PeerConnInfo,
};

type ArcPeerConn = Arc<PeerConn>;
type ConnMap = Arc<DashMap<PeerConnId, ArcPeerConn>>;

pub struct Peer {
    pub peer_node_id: PeerId,
    conns: ConnMap,
    global_ctx: ArcGlobalCtx,

    packet_recv_chan: PacketRecvChan,

    close_event_sender: mpsc::Sender<PeerConnId>,
    close_event_listener: ScopedTask<()>,

    shutdown_notifier: Arc<tokio::sync::Notify>,

    default_conn_id: Arc<AtomicCell<PeerConnId>>,
    default_conn_id_clear_task: ScopedTask<()>,
    adaptive_selection: Option<Arc<Mutex<Selection<PeerConnId>>>>,
    path_eval_notify: Arc<tokio::sync::Notify>,
}

impl Peer {
    pub fn new(
        peer_node_id: PeerId,
        packet_recv_chan: PacketRecvChan,
        global_ctx: ArcGlobalCtx,
    ) -> Self {
        let conns: ConnMap = Arc::new(DashMap::new());
        let (close_event_sender, mut close_event_receiver) = mpsc::channel(10);
        let shutdown_notifier = Arc::new(tokio::sync::Notify::new());
        let path_eval_notify = Arc::new(tokio::sync::Notify::new());

        let conns_copy = conns.clone();
        let shutdown_notifier_copy = shutdown_notifier.clone();
        let global_ctx_copy = global_ctx.clone();
        let path_eval_notify_close = path_eval_notify.clone();
        let close_event_listener = tokio::spawn(
            async move {
                loop {
                    select! {
                        ret = close_event_receiver.recv() => {
                            if ret.is_none() {
                                break;
                            }
                            let ret = ret.unwrap();
                            tracing::warn!(
                                ?peer_node_id,
                                ?ret,
                                "notified that peer conn is closed",
                            );

                            if let Some((_, conn)) = conns_copy.remove(&ret) {
                                global_ctx_copy.issue_event(GlobalCtxEvent::PeerConnRemoved(
                                    conn.get_conn_info(),
                                ));
                                shrink_dashmap(&conns_copy, Some(4));
                                path_eval_notify_close.notify_one();
                            }
                        }

                        _ = shutdown_notifier_copy.notified() => {
                            close_event_receiver.close();
                            tracing::warn!(?peer_node_id, "peer close event listener notified");
                        }
                    }
                }
                tracing::info!("peer {} close event listener exit", peer_node_id);
            }
            .instrument(tracing::info_span!(
                "peer_close_event_listener",
                ?peer_node_id,
            )),
        )
        .into();

        let default_conn_id = Arc::new(AtomicCell::new(PeerConnId::default()));

        let adaptive_selection = adaptive_paths::enabled().then(|| Arc::new(Mutex::new(Selection::default())));
        let adaptive_selection_copy = adaptive_selection.clone();
        let conns_copy = conns.clone();
        let default_conn_id_copy = default_conn_id.clone();
        let path_eval_notify_guard = path_eval_notify.clone();
        let default_conn_id_clear_task = ScopedTask::from(tokio::spawn(async move {
            loop {
                let Some(selection) = adaptive_selection_copy.as_ref() else {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    if conns_copy.len() > 1 {
                        default_conn_id_copy.store(PeerConnId::default());
                    }
                    continue;
                };
                select! {
                    _ = tokio::time::sleep(adaptive_paths::check_interval()) => {}
                    _ = path_eval_notify_guard.notified() => {}
                }
                let current = default_conn_id_copy.load();
                let current_removed =
                    current != PeerConnId::default() && !conns_copy.contains_key(&current);
                if conns_copy.len() > 1 || (current_removed && !conns_copy.is_empty()) {
                    let mut selection = selection.lock().unwrap();
                    let current_quality = conns_copy.get(&current)
                        .filter(|conn| !conn.is_closed())
                        .map(|conn| conn.quality());
                    let Some((candidate, quality)) = Self::best_live_conn(&conns_copy) else {
                        selection.clear();
                        continue;
                    };
                    let candidate_id = candidate.get_conn_id();
                    if candidate_id == current {
                        selection.clear();
                        continue;
                    }
                    let switch_reason = if current_removed {
                        Some(selection.on_path_closed())
                    } else {
                        selection.consider(Instant::now(), current_quality, (candidate_id, quality))
                    };
                    if let Some(reason) = switch_reason {
                        default_conn_id_copy.store(candidate_id);
                        tracing::info!(peer = peer_node_id, ?reason, rtt_us = quality.rtt_us,
                            jitter_us = quality.jitter_us, probe_loss_pct = quality.loss_percent,
                            queued_packets = quality.queued_packets, "terracotta path changed");
                    }
                }
            }
        }));

        Peer {
            peer_node_id,
            conns,
            packet_recv_chan,
            global_ctx,

            close_event_sender,
            close_event_listener,

            shutdown_notifier,
            default_conn_id,
            default_conn_id_clear_task,
            adaptive_selection,
            path_eval_notify,
        }
    }

    pub async fn add_peer_conn(&self, mut conn: PeerConn) {
        let close_notifier = conn.get_close_notifier();
        let conn_info = conn.get_conn_info();

        conn.start_recv_loop(self.packet_recv_chan.clone()).await;
        conn.start_pingpong_with_notify(
            self.adaptive_selection
                .as_ref()
                .map(|_| self.path_eval_notify.clone()),
        );
        self.conns.insert(conn.get_conn_id(), Arc::new(conn));

        let close_event_sender = self.close_event_sender.clone();
        tokio::spawn(async move {
            let conn_id = close_notifier.get_conn_id();
            if let Some(mut waiter) = close_notifier.get_waiter().await {
                let _ = waiter.recv().await;
            }
            if let Err(e) = close_event_sender.send(conn_id).await {
                tracing::warn!(?conn_id, "failed to send close event: {}", e);
            }
        });

        self.global_ctx
            .issue_event(GlobalCtxEvent::PeerConnAdded(conn_info));
    }

    fn best_live_conn(conns: &ConnMap) -> Option<(ArcPeerConn, Quality)> {
        conns
            .iter()
            .filter(|conn| !conn.is_closed())
            .map(|conn| (conn.value().clone(), conn.quality()))
            .min_by_key(|(conn, quality)| (quality.rank(), conn.get_conn_id()))
    }

    async fn select_conn(&self) -> Option<ArcPeerConn> {
        let default_conn_id = self.default_conn_id.load();
        if let Some(conn) = self.conns.get(&default_conn_id) {
            if self.adaptive_selection.is_none() || !conn.is_closed() {
                return Some(conn.clone());
            }
        }
        if let Some(selection) = self.adaptive_selection.as_ref() {
            let mut selection = selection.lock().unwrap();
            let latest = self.default_conn_id.load();
            if let Some(conn) = self.conns.get(&latest).filter(|conn| !conn.is_closed()) {
                return Some(conn.clone());
            }
            let (conn, quality) = Self::best_live_conn(&self.conns)?;
            let id = conn.get_conn_id();
            // Evidence-backed picks record Initial (no cooldown); a pick made
            // before any probe came back stays unvalidated, so the guard
            // loop's first measured comparison corrects it right away.
            selection.consider(Instant::now(), None, (id, quality));
            self.default_conn_id.store(id);
            tracing::info!(peer = self.peer_node_id, rtt_us = quality.rtt_us,
                jitter_us = quality.jitter_us, probe_loss_pct = quality.loss_percent,
                queued_packets = quality.queued_packets, "terracotta direct path ready");
            return Some(conn);
        }

        // find a conn with the smallest latency
        let mut min_latency = u64::MAX;
        for conn in self.conns.iter() {
            let latency = conn.value().get_stats().latency_us;
            if latency < min_latency {
                min_latency = latency;
                self.default_conn_id.store(conn.get_conn_id());
            }
        }

        self.conns
            .get(&self.default_conn_id.load())
            .map(|conn| conn.clone())
    }

    pub async fn send_msg(&self, msg: ZCPacket) -> Result<(), Error> {
        let Some(conn) = self.select_conn().await else {
            return Err(Error::PeerNoConnectionError(self.peer_node_id));
        };
        conn.send_msg(msg).await?;

        Ok(())
    }

    pub async fn close_peer_conn(&self, conn_id: &PeerConnId) -> Result<(), Error> {
        let has_key = self.conns.contains_key(conn_id);
        if !has_key {
            return Err(Error::NotFound);
        }
        self.close_event_sender.send(*conn_id).await.unwrap();
        Ok(())
    }

    pub async fn list_peer_conns(&self) -> Vec<PeerConnInfo> {
        let mut conns = vec![];
        for conn in self.conns.iter() {
            // do not lock here, otherwise it will cause dashmap deadlock
            conns.push(conn.clone());
        }

        let selected = self.adaptive_selection.as_ref().map(|state| {
            let reason = state.lock().unwrap().last_reason.unwrap_or(adaptive_paths::SwitchReason::Initial);
            (self.default_conn_id.load(), reason as u32)
        });
        let mut ret = Vec::new();
        for conn in conns {
            let mut info = conn.get_conn_info();
            if !info.is_closed {
                if let Some((_, reason)) = selected.filter(|(id, _)| *id == conn.get_conn_id()) {
                    info.path_change_reason = Some(reason);
                }
                ret.push(info);
            } else {
                let conn_id = info.conn_id.parse().unwrap();
                let _ = self.close_peer_conn(&conn_id).await;
            }
        }
        ret
    }

    pub fn has_directly_connected_conn(&self) -> bool {
        self.conns
            .iter()
            .any(|entry| !(entry.value()).is_hole_punched())
    }

    pub fn get_directly_connections(&self) -> DashSet<uuid::Uuid> {
        self.conns
            .iter()
            .filter(|entry| !(entry.value()).is_hole_punched())
            .map(|entry| (entry.value()).get_conn_id())
            .collect()
    }

    pub fn get_default_conn_id(&self) -> PeerConnId {
        self.default_conn_id.load()
    }

    pub fn is_congested(&self) -> bool {
        let default_id = self.default_conn_id.load();
        if let Some(conn) = self.conns.get(&default_id) {
            return conn.quality().queued_packets >= 64;
        }
        self.conns
            .iter()
            .any(|conn| !conn.is_closed() && conn.quality().queued_packets >= 64)
    }
}

// pritn on drop
impl Drop for Peer {
    fn drop(&mut self) {
        self.conns.retain(|_, conn| {
            self.global_ctx
                .issue_event(GlobalCtxEvent::PeerConnRemoved(conn.get_conn_info()));
            false
        });
        self.shutdown_notifier.notify_one();
        tracing::info!("peer {} drop", self.peer_node_id);
    }
}

#[cfg(test)]
mod tests {

    use tokio::time::timeout;

    use crate::{
        common::{global_ctx::tests::get_mock_global_ctx, new_peer_id},
        peers::{create_packet_recv_chan, peer_conn::PeerConn},
        tunnel::ring::create_ring_tunnel_pair,
    };

    use super::Peer;

    #[tokio::test]
    async fn close_peer() {
        let (local_packet_send, _local_packet_recv) = create_packet_recv_chan();
        let (remote_packet_send, _remote_packet_recv) = create_packet_recv_chan();
        let global_ctx = get_mock_global_ctx();
        let mut local_peer = Peer::new(new_peer_id(), local_packet_send, global_ctx.clone());
        local_peer.adaptive_selection = Some(Default::default());
        let remote_peer = Peer::new(new_peer_id(), remote_packet_send, global_ctx.clone());

        let (local_tunnel, remote_tunnel) = create_ring_tunnel_pair();
        let mut local_peer_conn =
            PeerConn::new(local_peer.peer_node_id, global_ctx.clone(), local_tunnel);
        let mut remote_peer_conn =
            PeerConn::new(remote_peer.peer_node_id, global_ctx.clone(), remote_tunnel);

        assert!(!local_peer_conn.handshake_done());
        assert!(!remote_peer_conn.handshake_done());

        let (a, b) = tokio::join!(
            local_peer_conn.do_handshake_as_client(),
            remote_peer_conn.do_handshake_as_server()
        );
        a.unwrap();
        b.unwrap();

        let local_conn_id = local_peer_conn.get_conn_id();

        local_peer.add_peer_conn(local_peer_conn).await;
        remote_peer.add_peer_conn(remote_peer_conn).await;

        assert_eq!(local_peer.list_peer_conns().await.len(), 1);
        assert_eq!(remote_peer.list_peer_conns().await.len(), 1);

        local_peer.select_conn().await.unwrap();
        assert!(local_peer.adaptive_selection.as_ref().unwrap().lock().unwrap().last_reason.is_none());
        let info = local_peer.list_peer_conns().await;
        assert_eq!(info[0].path_change_reason, Some(super::adaptive_paths::SwitchReason::Initial as u32));

        let close_handler =
            tokio::spawn(async move { local_peer.close_peer_conn(&local_conn_id).await });

        // wait for remote peer conn close
        timeout(std::time::Duration::from_secs(5), async {
            while !remote_peer.list_peer_conns().await.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();

        println!("wait for close handler");
        close_handler.await.unwrap().unwrap();
    }
}
