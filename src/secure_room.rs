use crate::identity::LocalIdentity;
use crate::mc::GameTarget;
use crate::room_controller::{Admission, AuthoritativeRoomController, Invitation, RoomConfig, Roster};
use crate::session::now_unix_secs;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::runtime::Runtime;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_rustls::{TlsAcceptor, TlsConnector};

mod member_rtt;

const ROOM_HOSTNAME: &str = "terralink-room.invalid";
const EXPORTER: &[u8] = b"terralink-room-join-v1";
const MAX_FRAME: usize = 16 * 1024;
const DATAGRAM_SIZE: usize = 65_507;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const CLOSE_NOTICE_GRACE: Duration = Duration::from_millis(950);

fn log_game_dial_failure(
    last: &parking_lot::Mutex<Option<std::time::Instant>>,
    stage: &str,
    error: &io::Error,
) {
    let mut last = last.lock();
    if last.is_none_or(|at| at.elapsed() >= Duration::from_secs(10)) {
        *last = Some(std::time::Instant::now());
        logging!("LAN", @WARN "{stage} failed: {:?}, socket error {:?}", error.kind(), error.raw_os_error());
    }
}
const PROXY_COPY_BUF_BYTES: usize = 32 * 1024;
const DRR_CHUNK_BYTES: usize = 16 * 1024;
const PLAYER_QUANTUM_BYTES: usize = 32 * 1024;
const PER_CONN_QUEUE_SLOTS: usize = 16;

#[derive(Clone, Copy, Debug)]
struct TransportTuning {
    nodelay: bool,
    copy_buf_bytes: usize,
    enable_fair_queue: bool,
}

impl Default for TransportTuning {
    fn default() -> Self {
        Self {
            nodelay: true,
            copy_buf_bytes: PROXY_COPY_BUF_BYTES,
            enable_fair_queue: true,
        }
    }
}

/// Enable low-latency TCP options (`TCP_NODELAY`) for Minecraft traffic
fn tune_game_tcp_socket(stream: &TcpStream, nodelay: bool) {
    let _ = stream.set_nodelay(nodelay);
}

/// Per-player DRR fair scheduler for `HostRoom` keyed by authenticated player identity
///
/// Core invariants:
/// 1. Account quota per authenticated `player_id`, not per TCP connection, so extra sockets gain no extra share
/// 2. Never hold scheduler locks across blocking I/O (`write_all` / `flush`), each connection owns a bounded `mpsc` queue and writer task
/// 3. Keep waiter queues strictly FIFO, fast paths must not jump ahead of queued waiters
/// 4. Throttle via async backpressure only, never drop reliable TCP game bytes
struct WaiterEntry {
    ticket: u64,
    wake: Arc<Notify>,
}

struct PlayerBucket {
    vtime: u64,
    waiters: VecDeque<WaiterEntry>,
    active_conns: usize,
    bytes_dispatched: u64,
    last_dispatched_at: Option<std::time::Instant>,
}

const ACTIVE_COMPETITOR_WINDOW: Duration = Duration::from_millis(5);
const IDLE_VTIME_RESET_WINDOW: Duration = Duration::from_millis(50);

#[derive(Default)]
struct SchedulerInner {
    players: HashMap<String, PlayerBucket>,
    virtual_clock: u64,
    granted_waiter: Option<u64>,
    total_waiters: usize,
}

pub struct HostFairScheduler {
    inner: parking_lot::Mutex<SchedulerInner>,
    next_ticket: AtomicU64,
    fair_yields: AtomicU64,
}

impl HostFairScheduler {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: parking_lot::Mutex::new(SchedulerInner::default()),
            next_ticket: AtomicU64::new(1),
            fair_yields: AtomicU64::new(0),
        })
    }

    pub fn fair_yields(&self) -> u64 {
        self.fair_yields.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn player_dispatched_bytes(&self, player_id: &str) -> u64 {
        self.inner
            .lock()
            .players
            .get(player_id)
            .map(|p| p.bytes_dispatched)
            .unwrap_or(0)
    }

    pub fn register_connection(&self, player_id: &str) {
        let mut g = self.inner.lock();
        let clock = g.virtual_clock;
        if let Some(bucket) = g.players.get_mut(player_id) {
            bucket.active_conns += 1;
        } else {
            g.players.insert(
                player_id.to_string(),
                PlayerBucket {
                    vtime: clock,
                    waiters: VecDeque::new(),
                    active_conns: 1,
                    bytes_dispatched: 0,
                    last_dispatched_at: None,
                },
            );
        }
    }

    pub fn unregister_connection(&self, player_id: &str) {
        let wake = {
            let mut g = self.inner.lock();
            let remove_player = if let Some(bucket) = g.players.get_mut(player_id) {
                bucket.active_conns = bucket.active_conns.saturating_sub(1);
                bucket.active_conns == 0 && bucket.waiters.is_empty()
            } else {
                false
            };
            if remove_player {
                g.players.remove(player_id);
            }
            Self::schedule_next_locked(&mut g)
        };
        if let Some(n) = wake {
            n.notify_one();
        }
    }

    /// Reserve `bytes` of send quota for `player_id` using an SFQ virtual clock
    /// Wake waiters individually (`O(1)`) to avoid thundering herds at 20 players, releasing all locks before enqueue or TLS I/O
    pub async fn acquire_player_credit(&self, player_id: &str, bytes: usize) {
        let cost = bytes.max(1) as u64;

        // Yield briefly when another active player lags by at least one quantum so multi-socket players cannot starve others
        for _ in 0..8 {
            let far_ahead = {
                let g = self.inner.lock();
                if let Some(me) = g.players.get(player_id) {
                    let now = std::time::Instant::now();
                    g.players.iter().any(|(pid, other)| {
                        pid != player_id
                            && other.active_conns > 0
                            && other
                                .last_dispatched_at
                                .is_some_and(|t| now.saturating_duration_since(t) < ACTIVE_COMPETITOR_WINDOW)
                            && me.vtime >= other.vtime.saturating_add(PLAYER_QUANTUM_BYTES as u64)
                    })
                } else {
                    false
                }
            };
            if !far_ahead {
                break;
            }
            self.fair_yields.fetch_add(1, Ordering::Relaxed);
            tokio::task::yield_now().await;
        }

        let ticket = self.next_ticket.fetch_add(1, Ordering::Relaxed);
        let wake = Arc::new(Notify::new());
        let guard = WaiterCleanupGuard {
            scheduler: self,
            player_id: player_id.to_string(),
            ticket,
            active: true,
        };

        let initial_wake = {
            let mut g = self.inner.lock();
            if g.total_waiters == 0 && g.granted_waiter.is_none() && g.players.len() <= 1 {
                if let Some(bucket) = g.players.get_mut(player_id) {
                    bucket.vtime = bucket.vtime.saturating_add(cost);
                    bucket.bytes_dispatched = bucket.bytes_dispatched.saturating_add(cost);
                    bucket.last_dispatched_at = Some(std::time::Instant::now());
                }
                guard.disarm();
                return;
            }
            let clock = g.virtual_clock;
            let now = std::time::Instant::now();
            let bucket = g.players.entry(player_id.to_string()).or_insert_with(|| {
                PlayerBucket {
                    vtime: clock,
                    waiters: VecDeque::new(),
                    active_conns: 1,
                    bytes_dispatched: 0,
                    last_dispatched_at: None,
                }
            });
            let genuinely_idle = bucket
                .last_dispatched_at
                .map_or(true, |t| now.saturating_duration_since(t) >= IDLE_VTIME_RESET_WINDOW);
            let min_allowed_vtime = clock.saturating_sub(PLAYER_QUANTUM_BYTES as u64);
            if genuinely_idle && bucket.waiters.is_empty() && bucket.vtime < min_allowed_vtime {
                bucket.vtime = min_allowed_vtime;
            }
            bucket.waiters.push_back(WaiterEntry {
                ticket,
                wake: wake.clone(),
            });
            g.total_waiters += 1;
            Self::schedule_next_locked(&mut g)
        };
        if let Some(n) = initial_wake {
            n.notify_one();
        }

        loop {
            let notified = wake.notified();
            let (granted, next_wake) = {
                let mut g = self.inner.lock();
                if g.granted_waiter == Some(ticket) {
                    g.granted_waiter = None;
                    let popped = if let Some(bucket) = g.players.get_mut(player_id) {
                        let was_front = if bucket.waiters.front().is_some_and(|w| w.ticket == ticket) {
                            bucket.waiters.pop_front();
                            true
                        } else {
                            false
                        };
                        bucket.vtime = bucket.vtime.saturating_add(cost);
                        bucket.bytes_dispatched = bucket.bytes_dispatched.saturating_add(cost);
                        bucket.last_dispatched_at = Some(std::time::Instant::now());
                        was_front
                    } else {
                        false
                    };
                    if popped {
                        g.total_waiters = g.total_waiters.saturating_sub(1);
                    }
                    (true, Self::schedule_next_locked(&mut g))
                } else {
                    (false, None)
                }
            };
            if granted {
                guard.disarm();
                if let Some(n) = next_wake {
                    n.notify_one();
                }
                return;
            }
            self.fair_yields.fetch_add(1, Ordering::Relaxed);
            notified.await;
        }
    }

    fn cancel_waiter(&self, player_id: &str, ticket: u64) {
        let next_wake = {
            let mut g = self.inner.lock();
            let (removed, evict) = if let Some(bucket) = g.players.get_mut(player_id) {
                let before = bucket.waiters.len();
                bucket.waiters.retain(|w| w.ticket != ticket);
                let removed = before - bucket.waiters.len();
                let evict = bucket.active_conns == 0 && bucket.waiters.is_empty();
                (removed, evict)
            } else {
                (0, false)
            };
            if removed > 0 {
                g.total_waiters = g.total_waiters.saturating_sub(removed);
            }
            if evict {
                g.players.remove(player_id);
            }
            if g.granted_waiter == Some(ticket) {
                g.granted_waiter = None;
            }
            Self::schedule_next_locked(&mut g)
        };
        if let Some(n) = next_wake {
            n.notify_one();
        }
    }

    fn schedule_next_locked(g: &mut SchedulerInner) -> Option<Arc<Notify>> {
        if g.granted_waiter.is_some() || g.total_waiters == 0 {
            return None;
        }
        let mut best: Option<(u64, u64, Arc<Notify>)> = None;
        for bucket in g.players.values() {
            let Some(front) = bucket.waiters.front() else {
                continue;
            };
            let key = (bucket.vtime, front.ticket);
            if best.as_ref().map_or(true, |(bv, bt, _)| key < (*bv, *bt)) {
                best = Some((bucket.vtime, front.ticket, front.wake.clone()));
            }
        }
        if let Some((min_vtime, ticket, wake)) = best {
            if min_vtime > g.virtual_clock {
                g.virtual_clock = min_vtime;
            }
            g.granted_waiter = Some(ticket);
            return Some(wake);
        }
        None
    }
}

struct WaiterCleanupGuard<'a> {
    scheduler: &'a HostFairScheduler,
    player_id: String,
    ticket: u64,
    active: bool,
}

impl<'a> WaiterCleanupGuard<'a> {
    fn disarm(mut self) {
        self.active = false;
    }
}

impl Drop for WaiterCleanupGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.scheduler.cancel_waiter(&self.player_id, self.ticket);
        }
    }
}

struct ConnRegistrationGuard {
    scheduler: Arc<HostFairScheduler>,
    player_id: String,
}

impl Drop for ConnRegistrationGuard {
    fn drop(&mut self) {
        self.scheduler.unregister_connection(&self.player_id);
    }
}

/// Per-connection bounded send queue with per-player DRR fair forwarding
///
/// Slow or stalled peers fill only their own bounded queue and never stall other players in the room
async fn copy_host_game_fair(
    channel: tokio_rustls::server::TlsStream<TcpStream>,
    game: TcpStream,
    player_id: String,
    scheduler: Arc<HostFairScheduler>,
    tuning: TransportTuning,
) -> io::Result<()> {
    if !tuning.enable_fair_queue {
        let mut channel = channel;
        let mut game = game;
        return tokio::io::copy_bidirectional_with_sizes(
            &mut channel,
            &mut game,
            tuning.copy_buf_bytes,
            tuning.copy_buf_bytes,
        )
        .await
        .map(|_| ());
    }

    scheduler.register_connection(&player_id);
    let _conn_guard = ConnRegistrationGuard {
        scheduler: scheduler.clone(),
        player_id: player_id.clone(),
    };

    let (mut tls_read, mut tls_write) = tokio::io::split(channel);
    let (mut game_read, mut game_write) = tokio::io::split(game);
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(PER_CONN_QUEUE_SLOTS);
    let copy_buf = tuning.copy_buf_bytes;

    let guest_to_host = async move {
        let mut buf = vec![0u8; copy_buf];
        loop {
            let n = tls_read.read(&mut buf).await?;
            if n == 0 {
                let _ = game_write.shutdown().await;
                return Ok::<(), io::Error>(());
            }
            game_write.write_all(&buf[..n]).await?;
        }
    };

    // Dedicated writer task per connection: run blocking TLS writes outside all scheduler locks
    let writer_task = async move {
        while let Some(chunk) = out_rx.recv().await {
            tls_write.write_all(&chunk).await?;
            if out_rx.is_empty() {
                tls_write.flush().await?;
            }
        }
        let _ = tls_write.flush().await;
        let _ = tls_write.shutdown().await;
        Ok::<(), io::Error>(())
    };

    // Host-to-guest reader: reserve local queue capacity first, then request per-player DRR quota with no locks held across I/O
    let host_to_guest = async move {
        let mut buf = vec![0u8; copy_buf];
        loop {
            let n = game_read.read(&mut buf).await?;
            if n == 0 {
                drop(out_tx);
                return Ok::<(), io::Error>(());
            }
            let mut offset = 0usize;
            while offset < n {
                let end = (offset + DRR_CHUNK_BYTES).min(n);
                // Wait for local queue capacity before requesting fair quota so a slow peer cannot block the scheduler
                let Ok(permit) = out_tx.reserve().await else {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "guest writer closed"));
                };
                scheduler
                    .acquire_player_credit(&player_id, end - offset)
                    .await;
                permit.send(buf[offset..end].to_vec());
                offset = end;
            }
        }
    };

    tokio::try_join!(guest_to_host, host_to_guest, writer_task).map(|_| ())
}

pub fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2).enable_all().thread_name("lanori-room").build()
        .expect("room runtime initialization"))
}

#[derive(Serialize, Deserialize)]
enum Request {
    Offer,
    Admit {
        invite: Invitation,
        id: String,
        name: String,
        signature: String,
        #[serde(default)]
        report_closed: bool,
    },
    Roster {
        token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nickname: Option<String>,
        #[serde(default)]
        sample_rtt: bool,
    },
    WatchClose {
        token: String,
        #[serde(default)]
        detailed: bool,
        #[serde(default)]
        game_end: bool,
        #[serde(default)]
        lan_updates: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_nickname_revision: Option<u64>,
        #[serde(default)]
        after_lan_revision: Option<u64>,
    },
    RttResponder { token: String },
    RttSource { token: String },
    Leave { token: String },
    Game {
        token: String,
        #[serde(default)]
        probe: bool,
    },
    Datagram { token: String },
}

#[derive(Clone)]
struct HostGame {
    target: Option<GameTarget>,
    lan_payload: Option<Arc<str>>,
    lan_received: Option<std::time::Instant>,
    revision: u64,
}

impl HostGame {
    fn snapshot(&self) -> GuestGame {
        let lan = self.target.and_then(|game| {
            Some(crate::room_controller::GameLan {
                port: std::num::NonZeroU16::new(game.port())?,
                payload: self.lan_payload.as_deref().map(str::to_owned),
            })
        });
        GuestGame { ready: Some(self.target.is_some()), lan, revision: Some(self.revision) }
    }

    fn fill_roster(&self, roster: &mut Roster) {
        let game = self.snapshot();
        roster.game_ready = game.ready;
        roster.game_lan = game.lan;
        roster.game_revision = game.revision;
    }
}

pub struct HostRoom {
    pub port: u16,
    game: watch::Sender<HostGame>,
    pub authority: Arc<AuthoritativeRoomController>,
    #[cfg(test)]
    scheduler: Arc<HostFairScheduler>,
    stopped: watch::Sender<bool>,
    listener: JoinHandle<()>,
}

impl HostRoom {
    pub(crate) fn start(
        config: RoomConfig,
        identity: LocalIdentity,
        name: String,
        code: String,
        game: GameTarget,
    ) -> Result<Self, String> {
        Self::start_with_tuning(
            config,
            identity,
            name,
            code,
            game,
            TransportTuning::default(),
        )
    }

    fn start_with_tuning(
        config: RoomConfig,
        identity: LocalIdentity,
        name: String,
        code: String,
        game: GameTarget,
        tuning: TransportTuning,
    ) -> Result<Self, String> {
        let cert = rcgen::generate_simple_self_signed(vec![ROOM_HOSTNAME.to_string()])
            .map_err(|e| e.to_string())?;
        let der = cert.cert.der().clone();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));
        let tls = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions().map_err(|e| e.to_string())?
            .with_no_client_auth().with_single_cert(vec![der.clone()], key).map_err(|e| e.to_string())?;
        let authority = AuthoritativeRoomController::create(config, identity, name, code, &der)?;
        let (socket, port) = listen_loopback().map_err(|e| e.to_string())?;
        crate::net::set_forbidden_game_ports(vec![port, game.port()]);
        let (stopped, stop) = watch::channel(false);
        let acceptor = TlsAcceptor::from(Arc::new(tls));
        let rules = authority.clone();
        let scheduler = HostFairScheduler::new();
        let sched_bg = scheduler.clone();
        let dial_failure = Arc::new(parking_lot::Mutex::new(None));
        let (game, _) = watch::channel(HostGame {
            target: Some(game),
            lan_payload: None,
            lan_received: None,
            revision: 1,
        });
        let game_target = game.clone();
        let listener = runtime().spawn(async move {
            let Ok(listener) = TcpListener::from_std(socket) else { return };
            let slots = Arc::new(Semaphore::new(64));
            let mut stop = stop;
            loop {
                let accepted = tokio::select! {
                    _ = stop.changed() => break,
                    value = listener.accept() => value,
                };
                let Ok((socket, _)) = accepted else { break };
                tune_game_tcp_socket(&socket, tuning.nodelay);
                let Ok(permit) = slots.clone().try_acquire_owned() else { continue };
                let acceptor = acceptor.clone();
                let rules = rules.clone();
                let stop = stop.clone();
                let scheduler = sched_bg.clone();
                let game_target = game_target.clone();
                let dial_failure = dial_failure.clone();
                tokio::spawn(async move {
                    let _ = handle_host(
                        socket,
                        acceptor,
                        rules,
                        game_target,
                        stop,
                        permit,
                        scheduler,
                        tuning,
                        &dial_failure,
                    )
                    .await;
                });
            }
        });
        Ok(Self {
            port,
            game,
            authority,
            #[cfg(test)]
            scheduler,
            stopped,
            listener,
        })
    }

    pub(crate) fn set_game(&self, next: Option<GameTarget>) {
        self.game.send_if_modified(|game| {
            if game.target == next {
                return false;
            }
            if let Some(target) = next {
                let port = target.port();
                crate::net::set_forbidden_game_ports(vec![self.port, port]);
                logging!("LAN", "Host game ready on port {port}");
            } else {
                logging!("LAN", "Host game target unavailable; pausing new game flows");
            }
            game.target = next;
            game.lan_payload = None;
            game.lan_received = None;
            game.revision += 1;
            true
        });
    }

    #[cfg(windows)]
    pub(crate) fn refresh_lan(&self, target: GameTarget, scanner: &crate::mc::scanning::MinecraftScanner) {
        let announcement = crate::mc::windows::owns_lan_sender(target, &scanner.announcements());
        self.game.send_if_modified(|game| {
            if game.target != Some(target)
                || game.lan_payload.as_deref() == announcement.as_ref().map(|packet| packet.payload.as_ref())
            {
                return false;
            }
            if let Some(packet) = announcement {
                logging!("LAN", @DEBUG "Host LAN payload verified for port {} ({} UTF-8 bytes)", target.port(), packet.payload.len());
                game.lan_received = Some(packet.received);
                game.lan_payload = Some(packet.payload);
            } else {
                logging!("LAN", @DEBUG "Host LAN payload expired for port {}; authenticated target remains available", target.port());
                game.lan_received = None;
                game.lan_payload = None;
            }
            game.revision += 1;
            true
        });
    }

}

impl Drop for HostRoom {
    fn drop(&mut self) {
        self.authority.close();
        self.stopped.send_replace(true);
        self.listener.abort();
        crate::net::set_forbidden_game_ports(Vec::new());
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_host(
    socket: TcpStream,
    acceptor: TlsAcceptor,
    authority: Arc<AuthoritativeRoomController>,
    game_target: watch::Sender<HostGame>,
    mut stop: watch::Receiver<bool>,
    handshake: OwnedSemaphorePermit,
    scheduler: Arc<HostFairScheduler>,
    tuning: TransportTuning,
    dial_failure: &parking_lot::Mutex<Option<std::time::Instant>>,
) -> io::Result<()> {
    let (mut channel, request) = tokio::select! {
        _ = stop.changed() => return Ok(()),
        value = tokio::time::timeout(IO_TIMEOUT, async {
            let mut channel = acceptor.accept(socket).await?;
            let request = read_json(&mut channel).await?;
            Ok::<_, io::Error>((channel, request))
        }) => value??,
    };

    let _measurement_slot = matches!(request, Request::Roster { sample_rtt: true, .. })
        .then_some(handshake);
    match request {
        Request::Offer => write_json(&mut channel, &Some(authority.offer())).await,
        Request::Admit { invite, id, name, signature, report_closed } => {
            let proof = channel.get_ref().1.export_keying_material([0; 32], EXPORTER, None)
                .map_err(io::Error::other)?;
            let canonical = id.len() == 64 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            let mut result = if canonical && LocalIdentity::verify_hex(&id, &join_transcript(proof, &invite, &id, &name), &signature) {
                authority.admit(&invite, &id, &name, now_unix_secs())
            } else {
                Admission::Denied
            };
            if !report_closed && matches!(result, Admission::Closed) {
                result = Admission::Denied;
            }
            let received = if let Admission::Granted { roster, .. } = &mut result {
                let state = game_target.borrow();
                state.fill_roster(roster);
                state.lan_received
            } else {
                None
            };
            write_json(&mut channel, &result).await?;
            if let Some(received) = received {
                logging!("LAN", @DEBUG "Announcement forwarded after {} ms (host capture to admission write)", received.elapsed().as_millis());
            }
            Ok(())
        }
        Request::Roster { token, sample_rtt, nickname } => {
            let roster = authority.roster(Some(&token), nickname.as_deref()).map(|mut roster| {
                game_target.borrow().fill_roster(&mut roster);
                roster
            });
            let started = std::time::Instant::now();
            tokio::time::timeout(IO_TIMEOUT, write_json(&mut channel, &roster)).await??;
            if sample_rtt && roster.is_some() {
                let mut ack = [0];
                let received = tokio::select! {
                    _ = stop.changed() => return Ok(()),
                    result = tokio::time::timeout(Duration::from_millis(800), channel.read_exact(&mut ack)) => result,
                };
                if matches!(received, Ok(Ok(1))) && ack == [1] {
                    authority.record_member_rtt(&token, started.elapsed());
                }
            }
            Ok(())
        },
        Request::WatchClose {
            token, detailed, game_end, lan_updates, mut after_lan_revision, mut after_nickname_revision,
        } => {
            use crate::room_controller::CloseSubscription;
            let closed = match authority.subscribe_close(&token) {
                Some(CloseSubscription::Closed) => true,
                Some(CloseSubscription::Active { mut closed, mut revoked, mut nickname_changes, _slot }) => {
                    let mut unexpected = [0];
                    let deadline = tokio::time::sleep(Duration::from_secs(35));
                    tokio::pin!(deadline);
                    let mut game_changes = game_target.subscribe();
                    loop {
                        if *closed.borrow() || *revoked.borrow() {
                            break;
                        }
                        if let Some(after) = after_nickname_revision {
                            let revision = *nickname_changes.borrow_and_update();
                            if after != revision {
                                let update = NicknameUpdate { nickname_revision: revision };
                                tokio::select! {
                                    biased;
                                    _ = stop.changed() => return Ok(()),
                                    result = tokio::time::timeout(IO_TIMEOUT, write_json(&mut channel, &update)) => result??,
                                }
                                after_nickname_revision = Some(revision);
                            }
                        }
                        if lan_updates {
                            let (game, received) = {
                                let state = game_changes.borrow_and_update();
                                (state.snapshot(), state.lan_received)
                            };
                            if game.revision != after_lan_revision {
                                let revision = game.revision;
                                let update = LanUpdate { lan_update: game };
                                tokio::select! {
                                    biased;
                                    // Finish this frame before sending a terminal notice on the same stream
                                    _ = stop.changed() => return Ok(()),
                                    result = tokio::time::timeout(IO_TIMEOUT, write_json(&mut channel, &update)) => result??,
                                }
                                after_lan_revision = revision;
                                if let Some(received) = received {
                                    logging!("LAN", @DEBUG "Announcement forwarded after {} ms (host capture to authenticated notice write)", received.elapsed().as_millis());
                                }
                            }
                        }
                        tokio::select! {
                            biased;
                            _ = closed.changed() => break,
                            _ = revoked.changed() => break,
                            _ = stop.changed() => return Ok(()),
                            _ = channel.read(&mut unexpected) => return Ok(()),
                            _ = &mut deadline => return Ok(()),
                            _ = game_changes.changed(), if lan_updates => {}
                            _ = nickname_changes.changed(), if after_nickname_revision.is_some() => {}
                        }
                    }
                    authority.closed_for(&token)
                }
                None => false,
            };
            tokio::time::timeout(IO_TIMEOUT, async {
                if detailed {
                    let notice = if closed {
                        Some(if game_end && authority.game_ended() { RoomNotice::GameEnded } else { RoomNotice::Closed })
                    } else if authority.kicked_for(&token) { Some(RoomNotice::Kicked) }
                        else { None };
                    write_json(&mut channel, &notice).await?;
                } else {
                    write_json(&mut channel, &closed).await?;
                }
                channel.flush().await
            }).await?
        }
        Request::RttResponder { token } => member_rtt::serve_responder(channel, &authority, &token, stop).await,
        Request::RttSource { token } => member_rtt::serve_source(channel, &authority, &token, stop).await,
        Request::Leave { token } => {
            authority.leave(&token);
            write_json(&mut channel, &true).await
        }
        Request::Game { token, probe } => {
            let Some((player_id, mut revoke, _flow)) = authority.authorize_flow(&token) else {
                return write_json(&mut channel, &false).await;
            };
            let game = game_target.borrow().target;
            let Some(game) = game.filter(game_listener_ready) else {
                return write_json(&mut channel, &false).await;
            };
            tokio::select! {
                _ = revoke.changed() => Ok(()),
                _ = stop.changed() => Ok(()),
                result = async {
                    let stream = match tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(game.address)).await {
                        Ok(Ok(stream)) => stream,
                        Ok(Err(error)) => {
                            log_game_dial_failure(dial_failure, "Host game TCP connect", &error);
                            return write_json(&mut channel, &false).await;
                        }
                        Err(_) => {
                            log_game_dial_failure(dial_failure, "Host game TCP connect", &io::ErrorKind::TimedOut.into());
                            return write_json(&mut channel, &false).await;
                        }
                    };
                    if game_target.borrow().target != Some(game) || !game_listener_ready(&game) {
                        return write_json(&mut channel, &false).await;
                    }
                    if probe {
                        return write_json(&mut channel, &true).await;
                    }
                    tune_game_tcp_socket(&stream, tuning.nodelay);
                    write_json(&mut channel, &true).await?;
                    copy_host_game_fair(channel, stream, player_id, scheduler, tuning).await
                } => result,
            }
        }
        Request::Datagram { token } => {
            let Some((_player_id, mut revoke, _flow)) = authority.authorize_flow(&token) else {
                return write_json(&mut channel, &false).await;
            };
            let game = game_target.borrow().target;
            let Some(target) = game.filter(game_listener_ready) else {
                return write_json(&mut channel, &false).await;
            };
            tokio::select! {
                _ = revoke.changed() => Ok(()),
                _ = stop.changed() => Ok(()),
                result = async {
                    let loopback = if target.address.is_ipv4() {
                        SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
                    } else {
                        SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0))
                    };
                    let game = UdpSocket::bind(loopback).await?;
                    game.connect(target.address).await?;
                    write_json(&mut channel, &true).await?;
                    let (mut incoming, mut outgoing) = tokio::io::split(channel);
                    tokio::select! {
                        result = async {
                            loop {
                                let frame = read_datagram(&mut incoming).await?;
                                game.send(&frame).await?;
                            }
                        } => result,
                        result = async {
                            let mut buffer = vec![0; DATAGRAM_SIZE];
                            loop {
                                let size = game.recv(&mut buffer).await?;
                                write_datagram(&mut outgoing, &buffer[..size]).await?;
                            }
                        } => result,
                    }
                } => result,
            }
        }
    }
}

fn game_listener_ready(game: &GameTarget) -> bool {
    #[cfg(windows)]
    if game.owner.is_some() {
        return crate::mc::windows::listener_present(*game) == Some(true);
    }
    // Verify the Minecraft protocol on non-Windows before selecting the target port
    game.port() != 0
}

#[derive(Clone)]
pub struct RemoteRoom {
    port: u16,
    connector: TlsConnector,
    nodelay: bool,
}

pub struct RoomOffer {
    pub invite: Invitation,
    pub peer_certificate: Vec<u8>,
}

/// Bootstrap TLS verifier: keeps handshake signature checks active and defers certificate pinning to the caller
/// Trust is established only after verifying the offer signature and matching `RoomOffer::peer_certificate`, all game traffic uses pinned TLS
#[derive(Debug)]
struct OfferCertProbe;

impl rustls::client::danger::ServerCertVerifier for OfferCertProbe {
    fn verify_server_cert(&self, _end_entity: &CertificateDer<'_>, _intermediates: &[CertificateDer<'_>],
                          _server_name: &ServerName<'_>, _ocsp_response: &[u8],
                          _now: rustls::pki_types::UnixTime) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>,
                              dss: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>,
                              dss: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

/// Fetch the host-signed room offer over the bootstrap TLS connection
/// Callers must verify signature, expiry, invite code, and cert match before trusting the offer
#[cfg(not(target_os = "android"))]
pub async fn fetch_room_offer(port: u16) -> io::Result<RoomOffer> {
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions().map_err(io::Error::other)?
        .dangerous().with_custom_certificate_verifier(Arc::new(OfferCertProbe))
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(config));
    let socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    tune_game_tcp_socket(&socket, true);
    let mut channel = connector.connect(ServerName::try_from(ROOM_HOSTNAME).unwrap(), socket).await?;
    write_json(&mut channel, &Request::Offer).await?;
    let invite = read_json::<Option<Invitation>>(&mut channel).await?
        .ok_or_else(|| io::Error::other("room offer unavailable"))?;
    let peer_certificate = channel.get_ref().1.peer_certificates()
        .and_then(|certificates| certificates.first().map(|certificate| certificate.as_ref().to_vec()))
        .ok_or_else(|| io::Error::other("peer certificate unavailable"))?;
    Ok(RoomOffer { invite, peer_certificate })
}

impl RemoteRoom {
    pub fn new(port: u16, invite: &Invitation) -> io::Result<Self> {
        Self::new_with_nodelay(port, invite, true)
    }

    fn new_with_nodelay(port: u16, invite: &Invitation, nodelay: bool) -> io::Result<Self> {
        let mut roots = rustls::RootCertStore::empty();
        let certificate = invite.certificate().ok_or_else(|| io::Error::other("invalid room certificate"))?;
        roots.add(CertificateDer::from(certificate)).map_err(io::Error::other)?;
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions().map_err(io::Error::other)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self { port, connector: TlsConnector::from(Arc::new(config)), nodelay })
    }

    async fn connect(&self) -> io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
        let socket = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).await?;
        tune_game_tcp_socket(&socket, self.nodelay);
        self.connector.connect(ServerName::try_from(ROOM_HOSTNAME).unwrap(), socket).await
    }

    pub async fn admit(&self, identity: &LocalIdentity, name: &str, invite: &Invitation) -> io::Result<Admission> {
        tokio::time::timeout(IO_TIMEOUT, async {
            let mut channel = self.connect().await?;
            let proof = channel.get_ref().1.export_keying_material([0; 32], EXPORTER, None)
                .map_err(io::Error::other)?;
            let id = identity.public_key_hex.clone();
            let signature = identity.sign_hex(&join_transcript(proof, invite, &id, name));
            write_json(&mut channel, &Request::Admit {
                invite: invite.clone(), id, name: name.into(), signature, report_closed: true,
            }).await?;
            read_json(&mut channel).await
        }).await?
    }

    async fn request<R: DeserializeOwned>(&self, request: Request) -> io::Result<R> {
        tokio::time::timeout(IO_TIMEOUT, async {
            let mut channel = self.connect().await?;
            write_json(&mut channel, &request).await?;
            read_json(&mut channel).await
        }).await?
    }

    #[cfg(test)]
    pub async fn roster(&self, token: &str) -> io::Result<Option<Roster>> {
        self.timed_roster(token, None).await.map(|(roster, _)| roster)
    }

    pub(crate) async fn timed_roster(&self, token: &str, nickname: Option<String>) -> io::Result<(Option<Roster>, Duration)> {
        tokio::time::timeout(IO_TIMEOUT, async {
            let mut channel = self.connect().await?;
            let started = std::time::Instant::now();
            write_json(&mut channel, &Request::Roster { token: token.into(), sample_rtt: true, nickname }).await?;
            let roster: Option<Roster> = read_json(&mut channel).await?;
            let elapsed = started.elapsed();
            if roster.is_some() {
                let _ = tokio::time::timeout(Duration::from_millis(150), async {
                    channel.write_all(&[1]).await?;
                    channel.flush().await
                }).await;
            }
            Ok((roster, elapsed))
        }).await?
    }

    #[cfg(test)]
    fn watch_close(&self, token: String) -> RoomCloseWatch {
        self.watch_room(token, None, None)
    }

    fn watch_room(
        &self, token: String, game_ready: Option<watch::Sender<GuestGame>>,
        roster_wake: Option<std::sync::mpsc::SyncSender<()>>,
    ) -> RoomCloseWatch {
        let remote = self.clone();
        let (notify, received) = std::sync::mpsc::channel();
        let task = runtime().spawn(async move {
            let mut after_nickname_revision = roster_wake.as_ref().map(|_| 0);
            loop {
                let result = tokio::time::timeout(Duration::from_secs(40), async {
                    let mut channel = remote.connect().await?;
                    let after_lan_revision = game_ready.as_ref().and_then(|game| game.borrow().revision);
                    let request = Request::WatchClose {
                        token: token.clone(), detailed: true, game_end: true,
                        lan_updates: game_ready.is_some(), after_lan_revision, after_nickname_revision,
                    };
                    write_json(&mut channel, &request).await?;
                    loop {
                        match read_json::<RoomNoticeWire>(&mut channel).await? {
                            RoomNoticeWire::Lan(update) => {
                                if let Some(game) = &game_ready {
                                    update.lan_update.apply_to(game);
                                }
                            }
                            RoomNoticeWire::Nickname(update) => {
                                if let Some(wake) = &roster_wake {
                                    after_nickname_revision = Some(update.nickname_revision);
                                    let _ = wake.try_send(());
                                }
                            }
                            terminal => return Ok::<_, io::Error>(terminal.into_notice()),
                        }
                    }
                }).await;
                if let Ok(Ok(Some(notice))) = result {
                    let _ = notify.send(notice);
                    if let Some(wake) = &roster_wake {
                        let _ = wake.try_send(());
                    }
                    return;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        });
        RoomCloseWatch { received, task }
    }

    pub(crate) async fn close_notice(&self, token: &str) -> Option<RoomNotice> {
        // Recover a terminal notice when the roster disappears between watch connections
        tokio::time::timeout(CLOSE_NOTICE_GRACE, self.request::<RoomNoticeWire>(Request::WatchClose {
            token: token.to_owned(), detailed: true, game_end: true,
            lan_updates: false, after_lan_revision: None, after_nickname_revision: None,
        })).await.ok()?.ok()?.into_notice()
    }

    pub async fn leave(&self, token: String) {
        let _: io::Result<bool> = self.request(Request::Leave { token }).await;
    }

    async fn open_flow(&self, request: Request) -> io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
        tokio::time::timeout(IO_TIMEOUT, async {
            let mut channel = self.connect().await?;
            write_json(&mut channel, &request).await?;
            if !read_json::<bool>(&mut channel).await? {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "room flow unavailable"));
            }
            Ok(channel)
        }).await?
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomNotice {
    Closed,
    Kicked,
    GameEnded,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RoomNoticeWire {
    Lan(LanUpdate),
    Nickname(NicknameUpdate),
    Detailed(Option<RoomNotice>),
    Legacy(bool),
}

impl RoomNoticeWire {
    fn into_notice(self) -> Option<RoomNotice> {
        match self {
            Self::Lan(_) | Self::Nickname(_) => None,
            Self::Detailed(notice) => notice,
            Self::Legacy(closed) => closed.then_some(RoomNotice::Closed),
        }
    }
}

pub(crate) struct RoomCloseWatch {
    pub received: std::sync::mpsc::Receiver<RoomNotice>,
    task: JoinHandle<()>,
}

impl Drop for RoomCloseWatch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

static NEXT_GUEST_SESSION: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize, Deserialize)]
struct LanUpdate {
    lan_update: GuestGame,
}

#[derive(Serialize, Deserialize)]
struct NicknameUpdate {
    nickname_revision: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct GuestGame {
    ready: Option<bool>,
    lan: Option<crate::room_controller::GameLan>,
    revision: Option<u64>,
}

impl GuestGame {
    fn from_roster(roster: &Roster) -> Self {
        Self { ready: roster.game_ready, lan: roster.game_lan.clone(), revision: roster.game_revision }
    }

    fn apply_to(self, sender: &watch::Sender<Self>) {
        sender.send_if_modified(|current| {
            if self.revision < current.revision || *current == self {
                return false;
            }
            let changed = current.ready != self.ready
                || current.lan.as_ref().map(|lan| lan.port) != self.lan.as_ref().map(|lan| lan.port)
                || current.revision != self.revision;
            *current = self;
            changed
        });
    }
}

pub struct GuestRoom {
    session: u64,
    pub roster: Option<Roster>,
    pub(crate) nickname_update: Option<String>,
    pub(crate) roster_wake: Option<std::sync::mpsc::SyncSender<()>>,
    pub(crate) host_rtt: Option<(std::time::Instant, Duration)>,
    member_rtt: Option<member_rtt::GuestMemberRtt>,
    remote: RemoteRoom,
    token: String,
    pub local_port: u16,
    stopped: watch::Sender<bool>,
    game_ready: watch::Sender<GuestGame>,
    tcp: JoinHandle<()>,
    udp: JoinHandle<()>,
}

impl GuestRoom {
    pub(crate) fn start(remote: RemoteRoom, token: String, roster: &Roster, local_id: &str) -> io::Result<Self> {
        let game = GuestGame::from_roster(roster);
        let mut guest = Self::start_with_game(remote, token, game, TransportTuning::default())?;
        if roster.member_rtt {
            guest.member_rtt = Some(member_rtt::GuestMemberRtt::start(
                guest.remote.clone(), guest.token.clone(), guest.stopped.subscribe(), roster, local_id,
            ));
        }
        Ok(guest)
    }

    #[cfg(test)]
    fn start_legacy(remote: RemoteRoom, token: String, game_ready: Option<bool>) -> io::Result<Self> {
        Self::start_with_tuning(remote, token, game_ready, TransportTuning::default())
    }

    #[cfg(test)]
    fn start_with_tuning(
        remote: RemoteRoom,
        token: String,
        ready: Option<bool>,
        tuning: TransportTuning,
    ) -> io::Result<Self> {
        Self::start_with_game(remote, token, GuestGame { ready, lan: None, revision: None }, tuning)
    }

    fn start_with_game(
        remote: RemoteRoom,
        token: String,
        game: GuestGame,
        tuning: TransportTuning,
    ) -> io::Result<Self> {
        let (socket, local_port) = listen_loopback()?;
        let udp_socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, local_port))?;
        udp_socket.set_nonblocking(true)?;
        let listener = {
            let _runtime = runtime().enter();
            TcpListener::from_std(socket)?
        };
        let primary = listener.local_addr()?;
        let session = NEXT_GUEST_SESSION.fetch_add(1, Ordering::Relaxed);
        logging!("LAN", "Session {session}: local game proxy listening at {primary}");
        let (stopped, stop) = watch::channel(false);
        let (game_ready, mut readiness) = watch::channel(game);
        let tcp_remote = remote.clone();
        let tcp_token = token.clone();
        let mut tcp_stop = stop.clone();
        let tcp = runtime().spawn(async move {
            use crate::mc::lan::{ANNOUNCE_INTERVAL, Advertisements};

            let limit = Arc::new(Semaphore::new(32));
            let mut cadence = tokio::time::interval(ANNOUNCE_INTERVAL);
            cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut lan = Advertisements::new(session, primary);
            let mut probe = None;
            let mut game_verified = false;
            let mut waiting_for_game = false;
            let game_connected = Arc::new(AtomicBool::new(false));
            let dial_failure = Arc::new(parking_lot::Mutex::new(None));
            let mut game_attempt_seen = false;
            let mut announced = false;
            while !*tcp_stop.borrow() {
                let accepted = tokio::select! {
                    biased;
                    _ = tcp_stop.changed() => break,
                    changed = readiness.changed() => {
                        if changed.is_err() { break; }
                        probe = None;
                        game_verified = false;
                        lan.pause();
                        announced = false;
                        cadence.reset_immediately();
                        continue;
                    }
                    result = async { probe.as_mut().unwrap().await }, if probe.is_some() => {
                        probe = None;
                        game_verified = matches!(result, Ok(_));
                        if game_verified {
                            cadence.reset_immediately();
                        } else {
                            if !waiting_for_game {
                                logging!("LAN", @DEBUG "Session {session}: authenticated game route is not ready");
                            }
                            let retry = if waiting_for_game { Duration::from_secs(5) } else { Duration::from_millis(500) };
                            cadence.reset_after(retry);
                        }
                        waiting_for_game = !game_verified;
                        continue;
                    }
                    _ = cadence.tick() => {
                        if readiness.borrow().ready != Some(false) {
                            if game_verified && !announced {
                                logging!("LAN", "Session {session}: authenticated game route ready; starting local LAN discovery");
                                lan.announce_now();
                                announced = true;
                                cadence.reset_after(Duration::from_millis(300));
                            } else if game_verified {
                                lan.announce();
                            } else if probe.is_none() {
                                let request = Request::Game { token: tcp_token.clone(), probe: true };
                                probe = Some(Box::pin(tcp_remote.open_flow(request)));
                            }
                        }
                        continue;
                    }
                    value = listener.accept() => value,
                    (stream, peer, source) = std::future::poll_fn(|cx| lan.poll_accept(cx)) => {
                        // Non-loopback proxy listeners accept local machine connections only
                        if peer.ip() != source {
                            continue;
                        }
                        Ok((stream, peer))
                    }
                };
                let mut local = match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) => {
                        logging!("LAN", @WARN "Session {session}: loopback TCP proxy stopped: {error}");
                        break;
                    }
                };
                if *tcp_stop.borrow() {
                    break;
                }
                if !game_attempt_seen {
                    game_attempt_seen = true;
                    if let Ok(address) = local.local_addr() {
                        logging!("LAN", "Session {session}: local game TCP connection reached proxy {}", crate::mc::lan::endpoint_label(address));
                    }
                }
                if readiness.borrow().ready == Some(false) { continue; }
                tune_game_tcp_socket(&local, tuning.nodelay);
                let Ok(permit) = limit.clone().try_acquire_owned() else { continue };
                let remote = tcp_remote.clone();
                let token = tcp_token.clone();
                let mut stop = tcp_stop.clone();
                let game_connected = game_connected.clone();
                let dial_failure = dial_failure.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    tokio::select! {
                        _ = stop.changed() => {}
                        _ = async {
                            match remote.open_flow(Request::Game { token, probe: false }).await {
                                Ok(mut tls) => {
                                    if !game_connected.swap(true, Ordering::Relaxed) {
                                        logging!("LAN", "Session {session}: first authenticated game TCP flow connected");
                                    }
                                    let _ = tokio::io::copy_bidirectional_with_sizes(
                                        &mut local,
                                        &mut tls,
                                        tuning.copy_buf_bytes,
                                        tuning.copy_buf_bytes,
                                    ).await;
                                }
                                Err(error) => log_game_dial_failure(&dial_failure, "Guest game forwarding", &error),
                            }
                        } => {}
                    }
                });
            }
        });
        let udp = runtime().spawn(run_guest_datagrams(udp_socket, remote.clone(), token.clone(), stop));
        Ok(Self { session, roster: None, nickname_update: None, roster_wake: None, host_rtt: None, member_rtt: None, remote, token, local_port, stopped, game_ready, tcp, udp })
    }
}

impl GuestRoom {
    pub(crate) fn set_game_ready(&self, ready: Option<bool>) {
        self.game_ready.send_if_modified(|current| {
            if current.ready == ready { return false; }
            current.ready = ready;
            true
        });
    }

    pub(crate) fn sync_roster(&self, roster: &Roster) {
        GuestGame::from_roster(roster).apply_to(&self.game_ready);
        if let Some(rtt) = &self.member_rtt {
            rtt.sync(roster);
        }
    }

    pub(crate) fn member_rtt_ms(&self) -> std::collections::BTreeMap<String, f64> {
        let mut values = self.member_rtt.as_ref().map_or_else(Default::default, |rtt| rtt.milliseconds());
        if let (Some(host), Some((sampled, elapsed))) = (self.roster.as_ref().and_then(Roster::host_id), self.host_rtt)
            && sampled.elapsed() <= Duration::from_secs(8)
        {
            values.insert(host.to_owned(), elapsed.as_secs_f64() * 1000.0);
        }
        values
    }

    pub(crate) fn watch_close(&self) -> RoomCloseWatch {
        self.remote.watch_room(self.token.clone(), Some(self.game_ready.clone()), self.roster_wake.clone())
    }

    pub(crate) fn stop(&self, reason: &str) {
        if !self.stopped.send_replace(true) {
            if let Some(wake) = &self.roster_wake {
                let _ = wake.try_send(());
            }
            logging!("LAN", "Session {}: stopping guest proxy and advertisement ({reason})", self.session);
        }
    }

    pub fn notify_leave(&self) {
        self.stop("local leave");
        runtime().block_on(async {
            let _ = tokio::time::timeout(Duration::from_millis(700),
                self.remote.leave(self.token.clone())).await;
        });
    }
}

impl Drop for GuestRoom {
    fn drop(&mut self) {
        self.stop("session ended");
        self.tcp.abort();
        self.udp.abort();
    }
}

async fn run_guest_datagrams(socket: std::net::UdpSocket, remote: RemoteRoom, token: String,
                             mut stop: watch::Receiver<bool>) {
    let Ok(socket) = UdpSocket::from_std(socket) else { return };
    let socket = Arc::new(socket);
    let mut buffer = vec![0; DATAGRAM_SIZE];
    let mut flows = HashMap::<SocketAddr, mpsc::Sender<Vec<u8>>>::new();
    loop {
        let received = tokio::select! {
            _ = stop.changed() => break,
            received = socket.recv_from(&mut buffer) => received,
        };
        let Ok((size, source)) = received else { break };
        flows.retain(|_, sender| !sender.is_closed());
        if let Some(flow) = flows.get(&source) {
            let _ = flow.try_send(buffer[..size].to_vec());
            continue;
        }
        if flows.len() >= 16 { continue; }
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
        let _ = tx.try_send(buffer[..size].to_vec());
        flows.insert(source, tx);
        let socket = socket.clone();
        let remote = remote.clone();
        let token = token.clone();
        let mut flow_stop = stop.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = flow_stop.changed() => {}
                _ = async {
                    let Ok(channel) = remote.open_flow(Request::Datagram { token }).await else { return };
                    let (mut incoming, mut outgoing) = tokio::io::split(channel);
                    tokio::select! {
                        _ = async {
                            while let Ok(Some(frame)) = tokio::time::timeout(Duration::from_secs(45), rx.recv()).await {
                                if write_datagram(&mut outgoing, &frame).await.is_err() { break; }
                            }
                        } => {}
                        _ = async {
                            while let Ok(frame) = read_datagram(&mut incoming).await {
                                if socket.send_to(&frame, source).await.is_err() { break; }
                            }
                        } => {}
                    }
                } => {}
            }
        });
    }
}

fn join_transcript(proof: [u8; 32], invite: &Invitation, id: &str, name: &str) -> Vec<u8> {
    serde_json::to_vec(&(proof, &invite.room_id, invite.generation, invite.expiry, id, name)).unwrap()
}

fn listen_loopback() -> io::Result<(std::net::TcpListener, u16)> {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

async fn read_json<T: DeserializeOwned>(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<T> {
    let size = reader.read_u32().await? as usize;
    if size == 0 || size > MAX_FRAME { return Err(io::Error::other("room control frame size")); }
    let mut body = vec![0; size];
    reader.read_exact(&mut body).await?;
    serde_json::from_slice(&body).map_err(io::Error::other)
}

async fn write_json(writer: &mut (impl AsyncWrite + Unpin), data: &impl Serialize) -> io::Result<()> {
    let body = serde_json::to_vec(data).map_err(io::Error::other)?;
    if body.len() > MAX_FRAME { return Err(io::Error::other("room control frame size")); }
    writer.write_u32(body.len() as u32).await?;
    writer.write_all(&body).await?;
    writer.flush().await
}

async fn read_datagram(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let size = reader.read_u16().await? as usize;
    if size > DATAGRAM_SIZE { return Err(io::Error::other("game datagram size")); }
    let mut frame = vec![0; size];
    reader.read_exact(&mut frame).await?;
    Ok(frame)
}

async fn write_datagram(writer: &mut (impl AsyncWrite + Unpin), frame: &[u8]) -> io::Result<()> {
    writer.write_u16(frame.len() as u16).await?;
    writer.write_all(frame).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(seed: u8) -> LocalIdentity {
        LocalIdentity::test_identity(seed)
    }

    #[tokio::test]
    async fn bootstrap_offer_carries_a_signed_room_description() {
        let host = HostRoom::start(RoomConfig {
            name: "Offer check".into(),
            max_players: 3,
        }, identity(45), "Host".into(), "K/7M2X9A4P".into(), GameTarget::loopback(1)).unwrap();

        let offer = fetch_room_offer(host.port).await.unwrap();
        assert_eq!(offer.invite.network_code, "K/7M2X9A4P");
        assert_eq!(offer.invite.host, identity(45).public_key_hex);
        assert_eq!(offer.invite.certificate().as_deref(), Some(offer.peer_certificate.as_slice()));
        assert!(offer.invite.valid(now_unix_secs()));

        // Bootstrapped room offers must pass the same admission checks as pre-shared invites
        let remote = RemoteRoom::new(host.port, &offer.invite).unwrap();
        assert!(matches!(remote.admit(&identity(46), "Guest", &offer.invite).await.unwrap(),
            Admission::Granted { .. }));

        // Any tampered field invalidates the host signature
        let mut tampered = offer.invite.clone();
        tampered.generation = 99;
        assert!(!tampered.valid(now_unix_secs()));
        let mut stale = offer.invite.clone();
        stale.expiry = now_unix_secs();
        assert!(!stale.valid(now_unix_secs()));
    }

    #[tokio::test]
    async fn authenticated_close_notice_distinguishes_revocation_and_disconnect() {
        let config = RoomConfig {
            name: "Close notice".into(),
            max_players: 3,
        };
        let start = || HostRoom::start(config.clone(), identity(81), "Host".into(),
            "test-network".into(), GameTarget::loopback(25565)).unwrap();
        let host = start();
        let invite = host.authority.offer();
        let remote = RemoteRoom::new(host.port, &invite).unwrap();
        let guest = identity(82);
        let removed = identity(83);
        let Admission::Granted { token, .. } = remote.admit(&guest, "Guest", &invite).await.unwrap() else {
            panic!("guest was not admitted");
        };
        let Admission::Granted { token: removed_token, .. } =
            remote.admit(&removed, "Removed guest", &invite).await.unwrap() else {
                panic!("second guest was not admitted");
            };
        let watch = remote.watch_close(token.clone());
        let revoked = remote.watch_close(removed_token.clone());
        assert!(host.authority.kick(&removed.public_key_hex));
        host.authority.close_with_notice();

        let received = tokio::task::spawn_blocking(move || watch.received.recv_timeout(IO_TIMEOUT))
            .await.unwrap();
        assert!(matches!(received, Ok(RoomNotice::Closed)));
        let removed_notice = tokio::task::spawn_blocking(move || revoked.received.recv_timeout(IO_TIMEOUT))
            .await.unwrap();
        assert!(matches!(removed_notice, Ok(RoomNotice::Kicked)));
        assert!(remote.roster(&token).await.unwrap().is_none());
        assert_eq!(remote.close_notice(&token).await, Some(RoomNotice::Closed));
        assert_eq!(remote.close_notice(&removed_token).await, Some(RoomNotice::Kicked));
        assert_eq!(remote.close_notice(&"00".repeat(32)).await, None);
        for token in [removed_token, "00".repeat(32)] {
            assert!(!remote.request::<bool>(Request::WatchClose { token, detailed: false, game_end: false, lan_updates: false, after_lan_revision: None, after_nickname_revision: None }).await.unwrap());
        }
        assert!(matches!(remote.admit(&identity(84), "Late guest", &invite).await.unwrap(),
            Admission::Closed));
        let mut channel = remote.connect().await.unwrap();
        let proof = channel.get_ref().1.export_keying_material([0; 32], EXPORTER, None).unwrap();
        let legacy = identity(84);
        let name = "Late guest";
        let signature = legacy.sign_hex(&join_transcript(proof, &invite, &legacy.public_key_hex, name));
        let request = serde_json::json!({"Admit": {
            "invite": &invite, "id": legacy.public_key_hex, "name": name, "signature": signature
        }});
        write_json(&mut channel, &request).await.unwrap();
        assert!(matches!(read_json::<Admission>(&mut channel).await.unwrap(), Admission::Denied));
        drop(host);

        let host = start();
        let invite = host.authority.offer();
        let remote = RemoteRoom::new(host.port, &invite).unwrap();
        let Admission::Granted { token, .. } = remote.admit(&guest, "Guest", &invite).await.unwrap() else {
            panic!("guest was not admitted");
        };
        let watch = remote.watch_close(token.clone());
        drop(host);
        assert_eq!(remote.close_notice(&token).await, None);
        assert!(tokio::task::spawn_blocking(move || {
            watch.received.recv_timeout(Duration::from_millis(450)).is_err()
        }).await.unwrap());
        assert!(remote.admit(&guest, "Guest", &invite).await.is_err());
    }

    #[tokio::test]
    async fn authenticated_nickname_events_refresh_other_members_and_keep_close_notice() {
        let host = HostRoom::start(
            RoomConfig { name: "Nickname events".into(), max_players: 3 },
            identity(71), "Host".into(), "test-network".into(), GameTarget::loopback(25565),
        ).unwrap();
        let invite = host.authority.offer();
        let remote = RemoteRoom::new(host.port, &invite).unwrap();
        let first = identity(72);
        let second = identity(73);
        let Admission::Granted { token: sender, .. } = remote.admit(&first, "Guest", &invite).await.unwrap() else {
            panic!("first guest was not admitted");
        };
        let Admission::Granted { token: observer, .. } = remote.admit(&second, "Guest", &invite).await.unwrap() else {
            panic!("second guest was not admitted");
        };
        let (wake, updates) = std::sync::mpsc::sync_channel(1);
        let watch = remote.watch_room(observer.clone(), None, Some(wake));
        let wait = |updates: std::sync::mpsc::Receiver<()>| async move {
            tokio::task::spawn_blocking(move || {
                updates.recv_timeout(Duration::from_secs(2)).unwrap();
                updates
            }).await.unwrap()
        };

        let host_renamed = std::time::Instant::now();
        host.authority.rename_host("New");
        let updates = wait(updates).await;
        let roster = remote.roster(&observer).await.unwrap().unwrap();
        assert_eq!(roster.members[0].name, "New");
        println!("Host rename to observer roster: {} ms", host_renamed.elapsed().as_millis());

        let guest_renamed = std::time::Instant::now();
        let (reply, _) = remote.timed_roster(&sender, Some("Player".into())).await.unwrap();
        assert!(reply.unwrap().members.iter().any(|player| player.id == first.public_key_hex && player.name == "Player"));
        println!("Guest rename to authority reply: {} ms", guest_renamed.elapsed().as_millis());
        let _updates = wait(updates).await;
        let roster = remote.roster(&observer).await.unwrap().unwrap();
        assert!(roster.members.iter().any(|player| player.id == first.public_key_hex && player.name == "Player"));
        assert!(roster.members.iter().any(|player| player.id == second.public_key_hex && player.name == "Guest"));
        println!("Guest rename to observer roster: {} ms", guest_renamed.elapsed().as_millis());

        host.authority.close_with_notice();
        let notice = tokio::task::spawn_blocking(move || watch.received.recv_timeout(IO_TIMEOUT)).await.unwrap();
        assert_eq!(notice.unwrap(), RoomNotice::Closed);
    }

    #[tokio::test]
    async fn authenticated_game_end_notice_survives_lan_updates() {
        let host = HostRoom::start(
            RoomConfig { name: "Game end".into(), max_players: 2 },
            identity(81), "Host".into(), "test-network".into(), GameTarget::loopback(25565),
        ).unwrap();
        let invite = host.authority.offer();
        let remote = RemoteRoom::new(host.port, &invite).unwrap();
        let Admission::Granted { token, .. } = remote.admit(&identity(82), "Guest", &invite).await.unwrap() else {
            panic!("guest was not admitted");
        };
        let mut channel = remote.connect().await.unwrap();
        write_json(&mut channel, &Request::WatchClose {
            token: token.clone(), detailed: true, game_end: true,
            lan_updates: true, after_lan_revision: None, after_nickname_revision: None,
        }).await.unwrap();
        let first = tokio::time::timeout(IO_TIMEOUT, read_json::<RoomNoticeWire>(&mut channel)).await.unwrap().unwrap();
        assert!(matches!(first, RoomNoticeWire::Lan(_)));

        host.set_game(Some(GameTarget::loopback(25566)));
        assert!(host.authority.close_after_game());
        host.set_game(None);
        let notice = tokio::time::timeout(IO_TIMEOUT, async {
            loop {
                let frame = read_json::<RoomNoticeWire>(&mut channel).await.unwrap();
                if !matches!(frame, RoomNoticeWire::Lan(_)) {
                    break frame.into_notice();
                }
            }
        }).await.unwrap();
        assert_eq!(notice, Some(RoomNotice::GameEnded));
        assert!(remote.roster(&token).await.unwrap().is_none());
        assert_eq!(remote.close_notice(&token).await, Some(RoomNotice::GameEnded));
    }

    #[tokio::test]
    async fn production_tls_room_approval_and_revocation_preserve_other_game_streams() {
        let game = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = game.local_addr().unwrap().port();
        let datagrams = UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        let game_task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = game.accept().await {
                tokio::spawn(async move {
                    let (mut read, mut write) = stream.split();
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                });
            }
        });
        let udp_task = tokio::spawn(async move {
            let mut buffer = [0; 128];
            while let Ok((len, endpoint)) = datagrams.recv_from(&mut buffer).await {
                datagrams.send_to(&buffer[..len], endpoint).await.unwrap();
            }
        });

        let host = HostRoom::start(RoomConfig {
            name: "Room check".into(),
            max_players: 3,
        }, identity(1), "Host".into(), "test-network".into(), GameTarget::loopback(port)).unwrap();
        let invite = host.authority.offer();
        let remote = RemoteRoom::new(host.port, &invite).unwrap();
        let alice = identity(2);
        let bob = identity(3);

        assert!(matches!(remote.admit(&alice, "Alice", &invite).await.unwrap(), Admission::Granted { .. }));
        assert!(remote.open_flow(Request::Game { token: "0".repeat(64), probe: false }).await.is_err());

        let Admission::Granted { token: alice_token, roster } = remote.admit(&alice, "Alice", &invite).await.unwrap() else {
            panic!("approval did not grant game access");
        };
        assert_eq!(roster.members.len(), 2);
        assert!(matches!(remote.admit(&bob, "Bob", &invite).await.unwrap(), Admission::Granted { .. }));

        let Admission::Granted { token: bob_token, .. } = remote.admit(&bob, "Bob", &invite).await.unwrap() else {
            panic!("approval did not grant game access");
        };

        let first = GuestRoom::start_legacy(remote.clone(), alice_token.clone(), Some(true)).unwrap();
        let second = GuestRoom::start_legacy(remote.clone(), bob_token.clone(), Some(true)).unwrap();
        let mut first_stream = TcpStream::connect((Ipv4Addr::LOCALHOST, first.local_port)).await.unwrap();
        let mut other_stream = TcpStream::connect((Ipv4Addr::LOCALHOST, second.local_port)).await.unwrap();
        async fn roundtrip(s: &mut TcpStream, ping: &[u8; 4]) {
            tokio::time::timeout(IO_TIMEOUT, async {
                s.write_all(ping).await.unwrap();
                let mut result = [0; 4];
                s.read_exact(&mut result).await.unwrap();
                assert_eq!(&result, ping);
            }).await.unwrap();
        }
        roundtrip(&mut first_stream, b"ping").await;
        roundtrip(&mut other_stream, b"pong").await;

        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        udp.connect((Ipv4Addr::LOCALHOST, first.local_port)).await.unwrap();
        udp.send(b"udp").await.unwrap();
        let mut response = [0u8; 3];
        assert_eq!(tokio::time::timeout(IO_TIMEOUT, udp.recv(&mut response)).await.unwrap().unwrap(), 3);
        assert_eq!(&response, b"udp");

        assert!(host.authority.kick(&alice.public_key_hex));
        let mut probe = [0u8];
        let ended = tokio::time::timeout(IO_TIMEOUT, first_stream.read(&mut probe)).await.unwrap();
        assert!(matches!(ended, Ok(0) | Err(_)));
        assert!(remote.roster(&alice_token).await.unwrap().is_none());
        assert!(remote.open_flow(Request::Datagram { token: alice_token }).await.is_err());
        assert!(matches!(remote.admit(&alice, "Alice", &invite).await.unwrap(), Admission::Denied));
        assert!(matches!(remote.admit(&identity(4), "Other", &invite).await.unwrap(), Admission::Expired));
        roundtrip(&mut other_stream, b"keep").await;
        assert_eq!(remote.roster(&bob_token).await.unwrap().unwrap().members.len(), 2);

        game_task.abort();
        udp_task.abort();
    }

    #[tokio::test]
    async fn lan_endpoint_survives_discovery_switch_when_default_port_is_occupied() {
        use crate::mc::lan::Advertisements;
        use std::net::Ipv6Addr;

        async fn advertised_address(result: &UdpSocket) -> SocketAddr {
            let mut packet = [0; 512];
            let (size, sender) = tokio::time::timeout(IO_TIMEOUT, result.recv_from(&mut packet))
                .await.unwrap().unwrap();
            let payload = std::str::from_utf8(&packet[..size]).unwrap();
            let (_, tail) = payload.split_once("[/MOTD][AD]").unwrap();
            let port = tail.strip_suffix("[/AD]").unwrap().parse::<u16>().unwrap();
            SocketAddr::new(sender.ip(), port)
        }

        let _occupied = match TcpListener::bind((Ipv4Addr::LOCALHOST, 25565)).await {
            Ok(listener) => Some(listener),
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => None,
            Err(error) => panic!("cannot reserve fixture port: {error}"),
        };
        let outbound = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let host = HostRoom::start(
            RoomConfig { name: "LAN lifecycle fixture".into(), max_players: 3 },
            identity(113), "Host".into(), "lan-lifecycle-fixture".into(),
            GameTarget::loopback(outbound.local_addr().unwrap().port()),
        ).unwrap();
        let invite = host.authority.offer();
        let remote = RemoteRoom::new(host.port, &invite).unwrap();
        let Admission::Granted { token, .. } = remote.admit(&identity(114), "Guest", &invite).await.unwrap() else {
            panic!("guest admission");
        };
        let mut primary = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut lan = Advertisements::new(1, primary.local_addr().unwrap());
        let receiver6 = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).await.unwrap();
        let receiver4 = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        lan.send_fixture(Ipv6Addr::LOCALHOST.into(), receiver6.local_addr().unwrap()).unwrap();
        let ipv6 = advertised_address(&receiver6).await;
        lan.pause();
        lan.send_fixture(Ipv4Addr::LOCALHOST.into(), receiver4.local_addr().unwrap()).unwrap();
        let ipv4 = advertised_address(&receiver4).await;
        assert_eq!(ipv6.port(), ipv4.port());
        assert_ne!(ipv4.port(), 25565);

        for endpoint in [ipv6, ipv4] {
            let local_client = async {
                let mut game = TcpStream::connect(endpoint).await.unwrap();
                game.write_u8(23).await.unwrap();
                assert_eq!(game.read_u8().await.unwrap(), 42);
            };
            let forward = async {
                let mut local = if endpoint.is_ipv6() {
                    let (stream, peer, source) = std::future::poll_fn(|cx| lan.poll_accept(cx)).await;
                    assert_eq!(peer.ip(), source);
                    stream
                } else {
                    primary.accept().await.unwrap().0
                };
                let mut tunnel = remote.open_flow(Request::Game { token: token.clone(), probe: false }).await.unwrap();
                tokio::io::copy_bidirectional(&mut local, &mut tunnel).await.unwrap();
            };
            let game_server = async {
                let (mut game, _) = outbound.accept().await.unwrap();
                assert_eq!(game.read_u8().await.unwrap(), 23);
                game.write_u8(42).await.unwrap();
            };
            tokio::time::timeout(IO_TIMEOUT, async {
                tokio::join!(local_client, forward, game_server);
            }).await.unwrap();
        }
        assert!(remote.open_flow(Request::Game { token: "00".repeat(32), probe: false }).await.is_err());

        lan.pause();
        assert!(TcpStream::connect(ipv6).await.is_ok());
        drop(lan);
        drop(primary);
        assert!(TcpStream::connect(ipv4).await.is_err());
        assert!(TcpStream::connect(ipv6).await.is_err());

        let _old_port = match TcpListener::bind(ipv4).await {
            Ok(listener) => Some(listener),
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => None,
            Err(error) => panic!("unexpected error reserving retired proxy port: {error}"),
        };
        primary = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        assert_ne!(primary.local_addr().unwrap().port(), ipv4.port());
        let mut new_lan = Advertisements::new(2, primary.local_addr().unwrap());
        new_lan.send_fixture(Ipv4Addr::LOCALHOST.into(), receiver4.local_addr().unwrap()).unwrap();
        assert_eq!(advertised_address(&receiver4).await, primary.local_addr().unwrap());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn lan_discovery_announces_and_retargets_an_authenticated_proxy() {
        use crate::mc::{LAN_GROUP, lan::JOIN_MOTD, scanning::MinecraftScanner};
        use socket2::{Domain, Socket, Type};

        async fn receive_port(socket: &UdpSocket, port: u16) -> SocketAddr {
            let expected = format!("[MOTD]{JOIN_MOTD}[/MOTD][AD]{port}[/AD]");
            let mut buffer = [0; 512];
            loop {
                let (count, source) = socket.recv_from(&mut buffer).await.unwrap();
                if buffer[..count] == *expected.as_bytes() {
                    return source;
                }
            }
        }

        async fn run_fixture(listener: TcpListener, reply: u8) {
            // Answer one Minecraft status query, then serve the data-plane probe
            let (mut status, _) = listener.accept().await.unwrap();
            let mut request = [0; 22];
            status.read_exact(&mut request).await.unwrap();
            assert_eq!(request[0], 19);
            status.write_all(b"\x04\x00\x02{}").await.unwrap();
            loop {
                let (mut game, _) = listener.accept().await.unwrap();
                match game.read_u8().await {
                    Ok(byte) => {
                        assert_eq!(byte, 42);
                        game.write_u8(reply).await.unwrap();
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {}
                    Err(error) => panic!("LAN fixture read failed: {error}"),
                }
            }
        }

        let first = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let first_port = first.local_addr().unwrap().port();
        let second = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let second_port = second.local_addr().unwrap().port();
        let first = tokio::spawn(run_fixture(first, 1));
        let second = tokio::spawn(run_fixture(second, 2));
        let scanner = MinecraftScanner::create(|motd| motd == "Lanori isolated test world");
        let sender = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket2::SockRef::from(&sender).set_multicast_if_v4(&Ipv4Addr::LOCALHOST).unwrap();
        sender.set_multicast_ttl_v4(0).unwrap();
        tokio::time::timeout(IO_TIMEOUT, async {
            while scanner.get_ports().len() != 2 {
                for port in [first_port, second_port] {
                    let packet = format!("[MOTD]Lanori isolated test world[/MOTD][AD]{port}[/AD]");
                    sender.send_to(packet.as_bytes(), LAN_GROUP).unwrap();
                }
                tokio::time::sleep(Duration::from_millis(75)).await;
            }
        }).await.expect("host scanner missed a local announcement");
        let ports = scanner.get_ports();
        assert!(ports.contains(&first_port) && ports.contains(&second_port));
        for port in [first_port, second_port] {
            assert_eq!(tokio::task::spawn_blocking(move || crate::mc::status::is_reachable((Ipv4Addr::LOCALHOST, port).into()))
                .await.unwrap(), true);
        }

        let receiver = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        receiver.set_reuse_address(true).unwrap();
        receiver.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, LAN_GROUP.port())).into()).unwrap();
        receiver.join_multicast_v4(LAN_GROUP.ip(), &Ipv4Addr::LOCALHOST).unwrap();
        receiver.set_nonblocking(true).unwrap();
        let receiver = UdpSocket::from_std(receiver.into()).unwrap();
        let host = HostRoom::start(RoomConfig { name: "Isolated LAN check".into(), max_players: 2 },
            identity(111), "Host".into(), "isolated-lan".into(), GameTarget::loopback(first_port)).unwrap();
        host.set_game(None);
        let invite = host.authority.offer();
        let remote = RemoteRoom::new(host.port, &invite).unwrap();
        let client = identity(112);
        let Admission::Granted { token, roster } = remote.admit(&client, "Guest", &invite).await.unwrap() else {
            panic!("guest did not receive room access");
        };
        assert_eq!(roster.game_ready, Some(false));
        let guest = GuestRoom::start_legacy(remote.clone(), token.clone(), roster.game_ready).unwrap();
        assert_ne!(guest.local_port, first_port);
        assert_ne!(guest.local_port, second_port);
        assert!(tokio::time::timeout(Duration::from_millis(500), receive_port(&receiver, guest.local_port)).await.is_err());

        host.set_game(Some(GameTarget::loopback(first_port)));
        guest.set_game_ready(remote.roster(&token).await.unwrap().unwrap().game_ready);
        let source = tokio::time::timeout(IO_TIMEOUT, receive_port(&receiver, guest.local_port)).await.unwrap();
        assert_eq!(source.ip(), Ipv4Addr::LOCALHOST);
        let address = (source.ip(), guest.local_port);
        let mut proxy = TcpStream::connect(address).await.unwrap();
        proxy.write_u8(42).await.unwrap();
        assert_eq!(tokio::time::timeout(IO_TIMEOUT, proxy.read_u8()).await.unwrap().unwrap(), 1);
        first.await.unwrap();
        drop(proxy);

        host.set_game(Some(GameTarget::loopback(second_port)));
        let mut proxy = TcpStream::connect(address).await.unwrap();
        proxy.write_u8(42).await.unwrap();
        assert_eq!(tokio::time::timeout(IO_TIMEOUT, proxy.read_u8()).await.unwrap().unwrap(), 2);
        second.await.unwrap();
        drop(proxy);
        assert!(host.authority.kick(&client.public_key_hex));
        assert!(remote.open_flow(Request::Game { token, probe: false }).await.is_err());
        guest.stop("isolated LAN test ended");
        let port = guest.local_port;
        drop(guest);
        tokio::time::timeout(IO_TIMEOUT, async {
            while TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.expect("old proxy did not close");
        while receiver.try_recv(&mut [0; 512]).is_ok() {}
        assert!(tokio::time::timeout(2 * crate::mc::lan::ANNOUNCE_INTERVAL, receive_port(&receiver, port)).await.is_err());
        println!("LAN fixture: two host ports accepted, source={}, host ports {first_port}/{second_port}, proxy port {port}; traffic verified and announcement stopped", source.ip());
    }

    #[tokio::test]
    async fn authenticated_lan_notice_delivers_changes_without_a_roster_poll() {
        let host = HostRoom::start(
            RoomConfig { name: "LAN notice check".into(), max_players: 2 },
            identity(71), "Host".into(), "lan-notice".into(), GameTarget::loopback(42001),
        ).unwrap();
        let invite = host.authority.offer();
        let remote = RemoteRoom::new(host.port, &invite).unwrap();
        let guest = identity(72);
        let Admission::Granted { token, roster } = remote.admit(&guest, "Guest", &invite).await.unwrap() else {
            panic!("guest did not receive room access");
        };
        let (state, mut updates) = watch::channel(GuestGame::from_roster(&roster));
        let notice = remote.watch_room(token, Some(state.clone()), None);

        host.set_game(Some(GameTarget::loopback(42002)));
        tokio::time::timeout(Duration::from_secs(2), updates.changed()).await.unwrap().unwrap();
        assert_eq!(updates.borrow_and_update().lan.as_ref().unwrap().port.get(), 42002);

        GuestGame::from_roster(&roster).apply_to(&state);
        assert_eq!(updates.borrow().lan.as_ref().unwrap().port.get(), 42002);
        host.set_game(None);
        tokio::time::timeout(Duration::from_secs(2), updates.changed()).await.unwrap().unwrap();
        assert_eq!(updates.borrow_and_update().ready, Some(false));

        assert!(host.authority.kick(&guest.public_key_hex));
        let closed = tokio::task::spawn_blocking(move || notice.received.recv_timeout(Duration::from_secs(2)))
            .await.unwrap().unwrap();
        assert_eq!(closed, RoomNotice::Kicked);
    }

    #[tokio::test]
    async fn room_edits_reach_existing_guests_and_share_the_admission_limit() {
        let config = |name: &str, max_players| RoomConfig { name: name.into(), max_players };
        let host = HostRoom::start(config("Original room", 8), identity(90), "Host".into(),
            "test-configuration".into(), GameTarget::loopback(1)).unwrap();
        let invite = host.authority.offer();
        let remote = RemoteRoom::new(host.port, &invite).unwrap();
        let Admission::Granted { token, .. } = remote.admit(&identity(91), "Guest", &invite).await.unwrap()
        else { panic!("first guest not admitted") };
        let (_, mut revoked, _slot) = host.authority.authorize_flow(&token).unwrap();
        let crate::room_controller::CloseSubscription::Active { mut nickname_changes, .. } =
            host.authority.subscribe_close(&token).unwrap() else { panic!("guest not subscribed") };
        host.authority.update_config(config("Renamed room", 20)).unwrap();
        nickname_changes.changed().await.unwrap();
        let guest = remote.roster(&token).await.unwrap().unwrap();
        assert_eq!((guest.room_name.as_str(), guest.capacity), ("Renamed room", 20));
        for seed in 92..=108 {
            assert!(matches!(remote.admit(&identity(seed), "Guest", &invite).await.unwrap(), Admission::Granted { .. }));
        }
        let (first, second) = (identity(109), identity(110));
        let (a, b) = tokio::join!(remote.admit(&first, "Guest", &invite), remote.admit(&second, "Guest", &invite));
        assert!(matches!((a.unwrap(), b.unwrap()),
            (Admission::Granted { .. }, Admission::Full) | (Admission::Full, Admission::Granted { .. })));
        for (name, cap) in [("Renamed again", 19), ("Renamed again", 21), ("Renamed again", 1), ("x", 20)] {
            assert!(host.authority.update_config(config(name, cap)).is_err());
        }
        let current = remote.roster(&token).await.unwrap().unwrap();
        assert_eq!((current.room_name.as_str(), current.capacity, current.members.len()), ("Renamed room", 20, 20));
        assert!(!*revoked.borrow_and_update());
        assert!(host.authority.kick(&first.public_key_hex) || host.authority.kick(&second.public_key_hex));
        let reduced = host.authority.update_config(config("Smaller room", 19)).unwrap();
        assert_eq!(reduced.capacity, reduced.members.len());
        assert!(matches!(remote.admit(&identity(111), "Guest", &host.authority.offer()).await.unwrap(), Admission::Full));
        assert_eq!(host.authority.offer().network_code, invite.network_code);
        assert!(serde_json::from_value::<Request>(serde_json::json!({
            "UpdateRoomConfig": { "token": token, "name": "Guest request", "capacity": 20 }
        })).is_err());
        host.authority.close();
        assert!(host.authority.update_config(config("Closed room", 20)).is_err());
    }

    #[tokio::test]
    async fn production_tls_room_admission_never_grants_player_twenty_one() {
        let host = HostRoom::start(RoomConfig {
            name: "Capacity check".into(),
            max_players: 20,
        }, identity(30), "Host".into(), "test-network".into(), GameTarget::loopback(1)).unwrap();
        let invite = host.authority.offer();
        let remote = RemoteRoom::new(host.port, &invite).unwrap();
        for seed in 1..=18 {
            assert!(matches!(remote.admit(&identity(seed), "Guest", &invite).await.unwrap(), Admission::Granted { .. }));
        }
        let guest_one = identity(19);
        let guest_two = identity(20);
        let (one, two) = tokio::join!(remote.admit(&guest_one, "One", &invite), remote.admit(&guest_two, "Two", &invite));
        assert!(matches!((one.unwrap(), two.unwrap()),
            (Admission::Granted { .. }, Admission::Full) | (Admission::Full, Admission::Granted { .. })));
        assert_eq!(host.authority.roster(None, None).unwrap().members.len(), 20);
    }
    #[cfg(target_os = "windows")]
    #[tokio::test]
    #[ignore = "requires TERRALINK_TEST_CORE pointing at the rebuilt Windows EasyTier core"]
    async fn guarded_local_room_runs_through_two_real_easytier_processes() {
        use std::path::PathBuf;
        use std::process::{Child, Command, Stdio};
        use std::os::windows::process::CommandExt;
        struct OwnedCore(Child);
        impl Drop for OwnedCore {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        fn free_port() -> u16 {
            std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port()
        }
        let exe = std::env::var_os("TERRALINK_TEST_CORE").map(PathBuf::from).unwrap();
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let game_port = server.local_addr().unwrap().port();
        let echo = tokio::spawn(async move {
            while let Ok((mut socket, _)) = server.accept().await {
                tokio::spawn(async move {
                    let (mut reader, mut writer) = socket.split();
                    let _ = tokio::io::copy(&mut reader, &mut writer).await;
                });
            }
        });
        let code = "K/7M2X9A4P";
        let room = crate::controller::scaffolding::parse(code).unwrap();
        let host = HostRoom::start(RoomConfig {
            name: "Isolated core verification".into(), max_players: 2,
        }, identity(40), "Host".into(), code.into(), GameTarget::loopback(game_port)).unwrap();
        // Guest starts with only the 10-char code, derives the network ID, and fetches the signed offer over a real tunnel
        let net = room.network_name.clone();
        let secret = room.network_secret.clone();
        let host_listen = free_port();
        let guest_proxy = free_port();
        let start = |args: Vec<String>| {
            let child = Command::new(&exe)
                .current_dir(exe.parent().unwrap())
                .args(["--no-tun", "--p2p-only", "--enable-kcp-proxy", "--bind-device=false",
                    "--stun-servers", "--stun-servers-v6", "--network-name", &net,
                    "--network-secret", &secret, "--rpc-portal", "127.0.0.1:0"])
                .args(args)
                .env("ET_TERRALINK_LOCAL_INGRESS_ONLY", "1")
                .env("ET_TERRACOTTA_ADAPTIVE_PATHS", "1")
                .env("ET_TERRACOTTA_KCP_PROTECT", "1")
                .env("ET_TERRACOTTA_RELAY_AUTH", "0")
                .env("ET_TERRACOTTA_RELAY_ROOM", &net)
                .env_remove("ET_TERRACOTTA_E2E_IDENTITY_FILE")
                .env_remove("ET_TERRACOTTA_E2E_TRUST_FILE")
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
                .creation_flags(0x08000000)
                .spawn().unwrap();
            let child = OwnedCore(child);
            crate::win_native::bind_owned_core(&child.0).unwrap();
            child
        };
        let _host_core = start(vec![
            "--ipv4=10.144.144.1".into(), format!("-l=tcp://127.0.0.1:{host_listen}"),
            format!("--hostname=terralink-room-{}", host.port),
            format!("--tcp-whitelist={}", host.port), "--udp-whitelist=0".into(),
        ]);
        let _guest_core = start(vec![
            "--ipv4=10.144.144.2".into(), "-l=tcp://127.0.0.1:0".into(),
            format!("-p=tcp://127.0.0.1:{host_listen}"), "--tcp-whitelist=0".into(),
            "--udp-whitelist=0".into(),
            format!("--port-forward=tcp://127.0.0.1:{guest_proxy}/10.144.144.1:{}", host.port),
        ]);
        let invite = tokio::time::timeout(Duration::from_secs(35), async {
            loop {
                match fetch_room_offer(guest_proxy).await {
                    Ok(offer) if offer.invite.network_code == code
                        && offer.invite.valid(now_unix_secs())
                        && offer.invite.certificate().as_deref() == Some(offer.peer_certificate.as_slice()) =>
                    {
                        break offer.invite;
                    }
                    _ => tokio::time::sleep(Duration::from_millis(500)).await,
                }
            }
        }).await.expect("the short-code tunnel should carry the signed room offer");
        let remote = RemoteRoom::new(guest_proxy, &invite).unwrap();
        let guest = identity(41);
        tokio::time::timeout(Duration::from_secs(35), async {
            loop {
                if let Ok(result) = remote.admit(&guest, "Guest", &invite).await {
                    assert!(matches!(result, Admission::Granted { .. }));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }).await.expect("real EasyTier peers should carry the room admission");

        let Admission::Granted { token, .. } = remote.admit(&guest, "Guest", &invite).await.unwrap() else {
            panic!("guest did not receive room access through EasyTier");
        };
        let tunnel = GuestRoom::start_legacy(remote.clone(), token.clone(), Some(true)).unwrap();
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, tunnel.local_port)).await.unwrap();
        tokio::time::timeout(IO_TIMEOUT, async {
            client.write_all(b"local-game-data").await.unwrap();
            let mut response = [0; 15];
            client.read_exact(&mut response).await.unwrap();
            assert_eq!(&response, b"local-game-data");
        }).await.unwrap();
        host.authority.update_config(RoomConfig {
            name: "Updated core room".into(), max_players: 8,
        }).unwrap();
        let current = remote.roster(&token).await.unwrap().unwrap();
        assert_eq!((current.room_name.as_str(), current.capacity), ("Updated core room", 8));
        tokio::time::timeout(IO_TIMEOUT, async {
            client.write_all(b"same-connection").await.unwrap();
            let mut response = [0; 15];
            client.read_exact(&mut response).await.unwrap();
            assert_eq!(&response, b"same-connection");
        }).await.unwrap();
        assert!(host.authority.kick(&guest.public_key_hex));
        let mut probe = [0u8; 1];
        let terminated = tokio::time::timeout(IO_TIMEOUT, client.read(&mut probe)).await.unwrap();
        assert!(matches!(terminated, Ok(0) | Err(_)));
        let invite = host.authority.offer();
        let guest = identity(42);
        assert!(matches!(remote.admit(&guest, "Next guest", &invite).await.unwrap(), Admission::Granted { .. }));

        let Admission::Granted { token, .. } = remote.admit(&guest, "Next guest", &invite).await.unwrap() else {
            panic!("next guest was not admitted through EasyTier");
        };
        let watch = remote.watch_close(token);
        host.authority.close_with_notice();
        assert!(tokio::task::spawn_blocking(move || watch.received.recv_timeout(IO_TIMEOUT))
            .await.unwrap().is_ok());
        echo.abort();
    }

    #[tokio::test]
    async fn twenty_player_concurrent_fair_queuing_and_21st_rejection() {
        // Simulate a 20-player room (1 host + 19 guests): 1 bulk burst, 18 interactive peers, and atomic `Full` rejection for the 21st
        let game = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let game_port = game.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = game.accept().await {
                let _ = s.set_nodelay(true);
                tokio::spawn(async move {
                    let mut tag = [0u8; 4];
                    if s.read_exact(&mut tag).await.is_err() {
                        return;
                    }
                    if &tag == b"BULK" {
                        // Stream 1 MiB of mock chunk data
                        let chunk = vec![0x5Au8; 16 * 1024];
                        for _ in 0..64 {
                            if s.write_all(&chunk).await.is_err() {
                                break;
                            }
                        }
                    } else {
                        // Interactive small-packet echo loop
                        let _ = s.write_all(&tag).await;
                        let mut buf = [0u8; 256];
                        while let Ok(n) = s.read(&mut buf).await {
                            if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                });
            }
        });

        let host = HostRoom::start(
            RoomConfig {
                name: "20P Stress".into(),
                max_players: 20,
            },
            identity(90),
            "Host".into(),
            "net-20p".into(),
            GameTarget::loopback(game_port),
        )
        .unwrap();
        let invite = host.authority.offer();
        let remote = RemoteRoom::new(host.port, &invite).unwrap();

        // Admit 19 guests concurrently (20 players total with host)
        let mut guests = Vec::new();
        for idx in 1..=19u8 {
            let id = identity(100 + idx);
            let Admission::Granted { token, .. } =
                remote.admit(&id, &format!("P{idx}"), &invite).await.unwrap()
            else {
                panic!("guest {idx} should be admitted within 20-player cap");
            };
            guests.push(GuestRoom::start_legacy(remote.clone(), token, Some(true)).unwrap());
        }
        assert_eq!(host.authority.roster(None, None).unwrap().members.len(), 20);

        // 21st player must be rejected with `Admission::Full`
        let overflow = identity(250);
        assert!(matches!(
            remote.admit(&overflow, "Overflow21", &invite).await.unwrap(),
            Admission::Full
        ));

        // Guest 0 pulls a 1 MiB chunk while guests 1..19 run 20 interactive probes each
        let heavy_port = guests[0].local_port;
        let heavy_task = tokio::spawn(async move {
            let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, heavy_port)).await.unwrap();
            let _ = s.set_nodelay(true);
            s.write_all(b"BULK").await.unwrap();
            let mut got = 0usize;
            let mut buf = vec![0u8; 16384];
            while got < 1024 * 1024 {
                let n = s.read(&mut buf).await.unwrap();
                assert!(n > 0, "reliable bulk TCP stream must never drop bytes");
                got += n;
            }
            got
        });

        let mut ping_tasks = Vec::new();
        for g in &guests[1..] {
            let p = g.local_port;
            ping_tasks.push(tokio::spawn(async move {
                let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, p)).await.unwrap();
                let _ = s.set_nodelay(true);
                let mut max_ms = 0.0f64;
                for _ in 0..20 {
                    let t0 = std::time::Instant::now();
                    s.write_all(b"PING").await.unwrap();
                    let mut resp = [0u8; 4];
                    s.read_exact(&mut resp).await.unwrap();
                    assert_eq!(&resp, b"PING");
                    max_ms = max_ms.max(t0.elapsed().as_secs_f64() * 1000.0);
                }
                max_ms
            }));
        }

        let bulk_got = tokio::time::timeout(Duration::from_secs(15), heavy_task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bulk_got, 1024 * 1024);

        let mut worst_ping_ms = 0.0f64;
        for t in ping_tasks {
            let m = tokio::time::timeout(Duration::from_secs(15), t)
                .await
                .unwrap()
                .unwrap();
            worst_ping_ms = worst_ping_ms.max(m);
        }
        // Interactive tail latency must stay tight under 20-player load plus a 1 MiB burst
        assert!(worst_ping_ms < 500.0, "worst interactive ping too high: {worst_ping_ms:.2} ms");
        srv.abort();
    }

    #[tokio::test]
    #[ignore = "controlled A/B benchmark across 2/5/10/20 players writing JSON evidence"]
    async fn bench_secure_room_ab_2_5_10_20_players() {
        use std::time::Instant;

        fn pct(vals: &mut [f64], p: f64) -> f64 {
            if vals.is_empty() { return 0.0; }
            vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let idx = ((p / 100.0) * ((vals.len() - 1) as f64)).round() as usize;
            (vals[idx.min(vals.len() - 1)] * 1000.0).round() / 1000.0
        }

        async fn run_scale(total_players: usize, optimized: bool) -> serde_json::Value {
            let game = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let game_port = game.local_addr().unwrap().port();
            let srv = tokio::spawn(async move {
                while let Ok((mut s, _)) = game.accept().await {
                    let _ = s.set_nodelay(optimized);
                    tokio::spawn(async move {
                        let mut tag = [0u8; 4];
                        if s.read_exact(&mut tag).await.is_err() { return; }
                        if &tag == b"BULK" {
                            let chunk = vec![0x5Au8; 16 * 1024];
                            for _ in 0..128 {
                                if s.write_all(&chunk).await.is_err() { break; }
                            }
                            let _ = s.write_all(b"DONE").await;
                        } else {
                            let _ = s.write_all(&tag).await;
                            let mut buf = [0u8; 256];
                            while let Ok(n) = s.read(&mut buf).await {
                                if n == 0 || s.write_all(&buf[..n]).await.is_err() { break; }
                            }
                        }
                    });
                }
            });

            let host = HostRoom::start(
                RoomConfig {
                    name: format!("Bench-{total_players}"),
                    max_players: 20,
                },
                identity(80),
                "Host".into(),
                format!("net-bench-{total_players}"),
                GameTarget::loopback(game_port),
            )
            .unwrap();
            let invite = host.authority.offer();
            let remote = RemoteRoom::new(host.port, &invite).unwrap();

            let guest_count = total_players - 1;
            let mut guests = Vec::with_capacity(guest_count);
            for i in 1..=guest_count {
                let id = identity((120 + i) as u8);
                let Admission::Granted { token, .. } =
                    remote.admit(&id, &format!("G{i}"), &invite).await.unwrap()
                else {
                    panic!("failed to admit guest {i}");
                };
                guests.push(GuestRoom::start_legacy(remote.clone(), token, Some(true)).unwrap());
            }

            let t0 = Instant::now();
            let heavy_port = guests[0].local_port;
            let heavy_task = tokio::spawn(async move {
                let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, heavy_port)).await.unwrap();
                let _ = s.set_nodelay(optimized);
                s.write_all(b"BULK").await.unwrap();
                let mut got = 0usize;
                let mut buf = vec![0u8; 16384];
                while got < 2 * 1024 * 1024 + 4 {
                    let n = s.read(&mut buf).await.unwrap();
                    if n == 0 { break; }
                    got += n;
                }
                got
            });

            let mut tasks = Vec::new();
            let ping_targets: Vec<u16> = if guests.len() > 1 {
                guests[1..].iter().map(|g| g.local_port).collect()
            } else {
                vec![guests[0].local_port]
            };
            for p in ping_targets {
                tasks.push(tokio::spawn(async move {
                    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, p)).await.unwrap();
                    let _ = s.set_nodelay(optimized);
                    let mut samples = Vec::with_capacity(40);
                    let payload = [0x42u8; 128];
                    let mut resp = [0u8; 128];
                    for _ in 0..40 {
                        let ts = Instant::now();
                        s.write_all(&payload).await.unwrap();
                        s.read_exact(&mut resp).await.unwrap();
                        samples.push(ts.elapsed().as_secs_f64() * 1000.0);
                    }
                    samples
                }));
            }

            let bulk_bytes = heavy_task.await.unwrap();
            let mut all_rtts = Vec::new();
            for t in tasks {
                all_rtts.extend(t.await.unwrap());
            }
            let elapsed_s = t0.elapsed().as_secs_f64().max(0.001);
            srv.abort();

            serde_json::json!({
                "total_players": total_players,
                "mode": if optimized { "optimized_nodelay_drr" } else { "baseline_nagle_unpaced" },
                "samples": all_rtts.len(),
                "rtt_p50_ms": pct(&mut all_rtts, 50.0),
                "rtt_p95_ms": pct(&mut all_rtts, 95.0),
                "rtt_p99_ms": pct(&mut all_rtts, 99.0),
                "rtt_max_ms": pct(&mut all_rtts, 100.0),
                "bulk_bytes_delivered": bulk_bytes,
                "elapsed_s": (elapsed_s * 1000.0).round() / 1000.0,
                "host_upload_mib_s": (((bulk_bytes as f64) / (1024.0 * 1024.0) / elapsed_s) * 1000.0).round() / 1000.0,
            })
        }

        let mut rows = Vec::new();
        for n in [2usize, 5, 10, 20] {
            rows.push(run_scale(n, false).await);
            rows.push(run_scale(n, true).await);
        }
        let report = serde_json::json!({
            "benchmark": "secure_room_ab_2_5_10_20_players",
            "results": rows,
        });
        let out_path = std::env::var("TERRALINK_BENCH_OUT")
            .unwrap_or_else(|_| std::env::temp_dir().join("Lanori-SecureRoomBench.json").to_string_lossy().into_owned());
        std::fs::write(&out_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
        println!("SAVED_SECURE_ROOM_BENCH={out_path}");
    }

    #[tokio::test]
    async fn stalled_player_never_blocks_other_19_players_in_20_player_room() {
        let game = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let game_port = game.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = game.accept().await {
                let _ = s.set_nodelay(true);
                tokio::spawn(async move {
                    let mut tag = [0u8; 4];
                    if s.read_exact(&mut tag).await.is_err() {
                        return;
                    }
                    if &tag == b"STAL" {
                        // Push 8 MiB into the stalled peer to fill its TCP buffer and bounded queue
                        let block = vec![0xAAu8; 32 * 1024];
                        for _ in 0..256 {
                            if s.write_all(&block).await.is_err() {
                                break;
                            }
                        }
                    } else {
                        let _ = s.write_all(&tag).await;
                        let mut buf = [0u8; 256];
                        while let Ok(n) = s.read(&mut buf).await {
                            if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                });
            }
        });

        let host = HostRoom::start(
            RoomConfig {
                name: "Stall Isolation 20P".into(),
                max_players: 20,
            },
            identity(170),
            "Host".into(),
            "net-stall".into(),
            GameTarget::loopback(game_port),
        )
        .unwrap();
        let invite = host.authority.offer();
        let remote = RemoteRoom::new(host.port, &invite).unwrap();

        let mut guests = Vec::new();
        let mut guest_ids = Vec::new();
        for idx in 1..=19u8 {
            let id = identity(170 + idx);
            let Admission::Granted { token, .. } =
                remote.admit(&id, &format!("S{idx}"), &invite).await.unwrap()
            else {
                panic!("guest {idx} should be admitted");
            };
            guest_ids.push(id.public_key_hex);
            guests.push(GuestRoom::start_legacy(remote.clone(), token, Some(true)).unwrap());
        }

        // Guest 0 requests 8 MiB and never reads a byte to simulate a frozen peer
        let mut stalled_sock = TcpStream::connect((Ipv4Addr::LOCALHOST, guests[0].local_port))
            .await
            .unwrap();
        let _ = stalled_sock.set_nodelay(true);
        stalled_sock.write_all(b"STAL").await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;

        // The remaining 18 guests must keep exchanging interactive packets without stalling
        let mut ping_tasks = Vec::new();
        for g in &guests[1..] {
            let p = g.local_port;
            ping_tasks.push(tokio::spawn(async move {
                let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, p)).await.unwrap();
                let _ = s.set_nodelay(true);
                let mut worst = 0.0f64;
                for _ in 0..15 {
                    let t0 = std::time::Instant::now();
                    s.write_all(b"PING").await.unwrap();
                    let mut resp = [0u8; 4];
                    s.read_exact(&mut resp).await.unwrap();
                    assert_eq!(&resp, b"PING");
                    worst = worst.max(t0.elapsed().as_secs_f64() * 1000.0);
                }
                worst
            }));
        }

        let mut global_worst = 0.0f64;
        for t in ping_tasks {
            let w = tokio::time::timeout(Duration::from_secs(6), t)
                .await
                .expect("stalled player must never block other 18 guests")
                .unwrap();
            global_worst = global_worst.max(w);
        }
        assert!(
            global_worst < 400.0,
            "interactive worst RTT spiked under single stalled player: {global_worst:.2} ms"
        );

        // Kick the stalled peer, confirm clean queue teardown, and keep other guests healthy
        assert!(host.authority.kick(&guest_ids[0]));
        drop(stalled_sock);
        let mut check = TcpStream::connect((Ipv4Addr::LOCALHOST, guests[1].local_port))
            .await
            .unwrap();
        check.write_all(b"PING").await.unwrap();
        let mut resp = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(2), check.read_exact(&mut resp))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&resp, b"PING");
        srv.abort();
    }

    #[tokio::test]
    async fn same_player_multiple_connections_gets_no_extra_scheduling_share() {
        let sched = HostFairScheduler::new();
        let player_a = "player_a_multi_conn";
        let player_b = "player_b_single_conn";

        // Player A opens 4 concurrent sockets while player B opens 1
        for _ in 0..4 {
            sched.register_connection(player_a);
        }
        sched.register_connection(player_b);

        let barrier = Arc::new(tokio::sync::Barrier::new(5));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut handles = Vec::new();

        for _ in 0..4 {
            let s = sched.clone();
            let b = barrier.clone();
            let st = stop.clone();
            handles.push(tokio::spawn(async move {
                b.wait().await;
                let mut chunks = 0u64;
                while !st.load(Ordering::Relaxed) && chunks < 200 {
                    s.acquire_player_credit(player_a, DRR_CHUNK_BYTES).await;
                    chunks += 1;
                    tokio::task::yield_now().await;
                }
                chunks
            }));
        }

        let s_b = sched.clone();
        let b_b = barrier.clone();
        let st_b = stop.clone();
        let handle_b = tokio::spawn(async move {
            b_b.wait().await;
            let mut chunks = 0u64;
            while chunks < 100 {
                s_b.acquire_player_credit(player_b, DRR_CHUNK_BYTES).await;
                chunks += 1;
                tokio::task::yield_now().await;
            }
            st_b.store(true, Ordering::Relaxed);
            chunks
        });

        let b_chunks = tokio::time::timeout(Duration::from_secs(5), handle_b)
            .await
            .unwrap()
            .unwrap();
        let mut a_total_chunks = 0u64;
        for h in handles {
            a_total_chunks += tokio::time::timeout(Duration::from_secs(5), h)
                .await
                .unwrap()
                .unwrap();
        }
        for _ in 0..4 {
            sched.unregister_connection(player_a);
        }
        sched.unregister_connection(player_b);

        // Per-socket scheduling would give A ~4x share, per-player accounting keeps A and B near 1:1
        assert_eq!(b_chunks, 100);
        assert!(
            a_total_chunks <= b_chunks * 2,
            "4 connections from same player gained unfair scheduling share: A={a_total_chunks} vs B={b_chunks}"
        );
        assert!(sched.player_dispatched_bytes(player_a) == 0 && sched.player_dispatched_bytes(player_b) == 0,
            "unregistered players should be cleanly evicted");
    }

    #[tokio::test]
    async fn cancelled_waiter_never_deadlocks_remaining_players() {
        let sched = HostFairScheduler::new();
        sched.register_connection("p1");
        sched.register_connection("p2");

        // Canceling a waiting task mid-flight must hand the turn cleanly to `p2`
        let s1 = sched.clone();
        let t1 = tokio::spawn(async move {
            for _ in 0..50 {
                s1.acquire_player_credit("p1", DRR_CHUNK_BYTES).await;
            }
        });
        t1.abort();
        let _ = t1.await;

        let s2 = sched.clone();
        tokio::time::timeout(Duration::from_secs(2), async move {
            for _ in 0..20 {
                s2.acquire_player_credit("p2", DRR_CHUNK_BYTES).await;
            }
        })
        .await
        .expect("cancelled waiter must never deadlock remaining players");

        sched.unregister_connection("p1");
        sched.unregister_connection("p2");
    }

    #[tokio::test]
    #[ignore = "isolated-factor A/B benchmark separating TCP_NODELAY, copy buffer size, and fair queue"]
    async fn bench_secure_room_isolated_factors() {
        use std::time::Instant;

        fn pct(vals: &mut [f64], p: f64) -> f64 {
            if vals.is_empty() {
                return 0.0;
            }
            vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let idx = ((p / 100.0) * ((vals.len() - 1) as f64)).round() as usize;
            (vals[idx.min(vals.len() - 1)] * 1000.0).round() / 1000.0
        }

        async fn run_case(
            total_players: usize,
            label: &'static str,
            tuning: TransportTuning,
        ) -> serde_json::Value {
            let game = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let game_port = game.local_addr().unwrap().port();
            let srv = tokio::spawn(async move {
                while let Ok((mut s, _)) = game.accept().await {
                    let _ = s.set_nodelay(tuning.nodelay);
                    tokio::spawn(async move {
                        let mut tag = [0u8; 4];
                        if s.read_exact(&mut tag).await.is_err() {
                            return;
                        }
                        if &tag == b"BULK" {
                            let chunk = vec![0x5Au8; 16 * 1024];
                            for _ in 0..128 {
                                if s.write_all(&chunk).await.is_err() {
                                    break;
                                }
                            }
                            let _ = s.write_all(b"DONE").await;
                        } else {
                            let _ = s.write_all(&tag).await;
                            let mut buf = [0u8; 256];
                            while let Ok(n) = s.read(&mut buf).await {
                                if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    });
                }
            });

            let host = HostRoom::start_with_tuning(
                RoomConfig {
                    name: format!("Iso-{label}-{total_players}"),
                    max_players: 20,
                },
                identity(60),
                "Host".into(),
                format!("net-iso-{total_players}"),
                GameTarget::loopback(game_port),
                tuning,
            )
            .unwrap();
            let invite = host.authority.offer();
            let remote = RemoteRoom::new_with_nodelay(host.port, &invite, tuning.nodelay).unwrap();

            let guest_count = total_players - 1;
            let mut guests = Vec::with_capacity(guest_count);
            for i in 1..=guest_count {
                let id = identity((190 + i) as u8);
                let Admission::Granted { token, .. } =
                    remote.admit(&id, &format!("I{i}"), &invite).await.unwrap()
                else {
                    panic!("failed to admit guest {i}");
                };
                guests.push(GuestRoom::start_with_tuning(remote.clone(), token, Some(true), tuning).unwrap());
            }

            let t0 = Instant::now();
            let heavy_port = guests[0].local_port;
            let heavy_task = tokio::spawn(async move {
                let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, heavy_port)).await.unwrap();
                let _ = s.set_nodelay(tuning.nodelay);
                s.write_all(b"BULK").await.unwrap();
                let mut got = 0usize;
                let mut buf = vec![0u8; 16384];
                while got < 2 * 1024 * 1024 + 4 {
                    let n = s.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    got += n;
                }
                got
            });

            let mut tasks = Vec::new();
            let ping_targets: Vec<u16> = if guests.len() > 1 {
                guests[1..].iter().map(|g| g.local_port).collect()
            } else {
                vec![guests[0].local_port]
            };
            for p in ping_targets {
                tasks.push(tokio::spawn(async move {
                    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, p)).await.unwrap();
                    let _ = s.set_nodelay(tuning.nodelay);
                    let mut samples = Vec::with_capacity(40);
                    let payload = [0x42u8; 128];
                    let mut resp = [0u8; 128];
                    for _ in 0..40 {
                        let ts = Instant::now();
                        s.write_all(&payload).await.unwrap();
                        s.read_exact(&mut resp).await.unwrap();
                        samples.push(ts.elapsed().as_secs_f64() * 1000.0);
                    }
                    samples
                }));
            }

            let bulk_bytes = heavy_task.await.unwrap();
            let mut all_rtts = Vec::new();
            for t in tasks {
                all_rtts.extend(t.await.unwrap());
            }
            let elapsed_s = t0.elapsed().as_secs_f64().max(0.001);
            let fair_yields = host.scheduler.fair_yields();
            srv.abort();

            serde_json::json!({
                "total_players": total_players,
                "config": label,
                "nodelay": tuning.nodelay,
                "copy_buf_bytes": tuning.copy_buf_bytes,
                "fair_queue": tuning.enable_fair_queue,
                "fair_yields": fair_yields,
                "samples": all_rtts.len(),
                "rtt_p50_ms": pct(&mut all_rtts, 50.0),
                "rtt_p95_ms": pct(&mut all_rtts, 95.0),
                "rtt_p99_ms": pct(&mut all_rtts, 99.0),
                "rtt_max_ms": pct(&mut all_rtts, 100.0),
                "bulk_bytes_delivered": bulk_bytes,
                "elapsed_s": (elapsed_s * 1000.0).round() / 1000.0,
                "host_upload_mib_s": (((bulk_bytes as f64) / (1024.0 * 1024.0) / elapsed_s) * 1000.0).round() / 1000.0,
            })
        }

        let configs = [
            (
                "A_baseline_nagle_8k_unpaced",
                TransportTuning {
                    nodelay: false,
                    copy_buf_bytes: 8 * 1024,
                    enable_fair_queue: false,
                },
            ),
            (
                "B_nodelay_only_8k_unpaced",
                TransportTuning {
                    nodelay: true,
                    copy_buf_bytes: 8 * 1024,
                    enable_fair_queue: false,
                },
            ),
            (
                "C_nodelay_32k_unpaced",
                TransportTuning {
                    nodelay: true,
                    copy_buf_bytes: 32 * 1024,
                    enable_fair_queue: false,
                },
            ),
            (
                "D_nodelay_32k_fair_queue",
                TransportTuning {
                    nodelay: true,
                    copy_buf_bytes: 32 * 1024,
                    enable_fair_queue: true,
                },
            ),
        ];

        let mut rows = Vec::new();
        for n in [2usize, 5, 10, 20] {
            for (label, tuning) in configs {
                rows.push(run_case(n, label, tuning).await);
            }
        }
        let report = serde_json::json!({
            "benchmark": "secure_room_isolated_factors_2_5_10_20_players",
            "results": rows,
        });
        let out_path = std::env::var("TERRALINK_ISOLATED_BENCH_OUT").unwrap_or_else(|_| {
            std::env::temp_dir().join("Lanori-IsolatedFactors.json").to_string_lossy().into_owned()
        });
        std::fs::write(&out_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
        println!("SAVED_ISOLATED_BENCH={out_path}");
    }

    #[tokio::test]
    #[ignore = "multi-round 20-player fair-queue evaluation with uplink cap, slow receiver, and multi-burst"]
    async fn bench_secure_room_r3_comprehensive() {
        use std::time::Instant;

        fn pct(vals: &mut [f64], p: f64) -> f64 {
            if vals.is_empty() {
                return 0.0;
            }
            vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let idx = ((p / 100.0) * ((vals.len() - 1) as f64)).round() as usize;
            (vals[idx.min(vals.len() - 1)] * 1000.0).round() / 1000.0
        }

        async fn run_scenario(
            scenario: &'static str,
            label: &'static str,
            round: usize,
            tuning: TransportTuning,
            bulk_guests: usize,
            bulk_bytes_each: usize,
            host_cap_bytes_per_sec: Option<usize>,
            slow_guest_bps: Option<usize>,
        ) -> serde_json::Value {
            let game = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let game_port = game.local_addr().unwrap().port();
            let srv = tokio::spawn(async move {
                let global_pace = Arc::new(tokio::sync::Mutex::new(Instant::now()));
                while let Ok((mut s, _)) = game.accept().await {
                    let _ = s.set_nodelay(tuning.nodelay);
                    let pace = global_pace.clone();
                    tokio::spawn(async move {
                        let mut tag = [0u8; 4];
                        if s.read_exact(&mut tag).await.is_err() {
                            return;
                        }
                        if &tag == b"BULK" || &tag == b"SLOW" {
                            let total = if &tag == b"SLOW" { 256 * 1024 } else { bulk_bytes_each };
                            let chunk = vec![0x5Au8; 16 * 1024];
                            let mut sent = 0usize;
                            while sent < total {
                                let n = (total - sent).min(chunk.len());
                                if let Some(cap) = host_cap_bytes_per_sec {
                                    let wait_until = {
                                        let mut next = pace.lock().await;
                                        let now = Instant::now();
                                        let start = (*next).max(now);
                                        let dur = Duration::from_secs_f64(n as f64 / cap as f64);
                                        *next = start + dur;
                                        start
                                    };
                                    let now = Instant::now();
                                    if wait_until > now {
                                        tokio::time::sleep(wait_until - now).await;
                                    }
                                }
                                if s.write_all(&chunk[..n]).await.is_err() {
                                    break;
                                }
                                sent += n;
                            }
                            let _ = s.write_all(b"DONE").await;
                        } else {
                            let _ = s.write_all(&tag).await;
                            let mut buf = [0u8; 256];
                            while let Ok(n) = s.read(&mut buf).await {
                                if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    });
                }
            });

            let host = HostRoom::start_with_tuning(
                RoomConfig {
                    name: format!("R3-{scenario}-{label}-{round}"),
                    max_players: 20,
                },
                identity(65),
                "Host".into(),
                format!("net-r3-{round}"),
                GameTarget::loopback(game_port),
                tuning,
            )
            .unwrap();
            let invite = host.authority.offer();
            let remote = RemoteRoom::new_with_nodelay(host.port, &invite, tuning.nodelay).unwrap();

            let mut guests = Vec::with_capacity(19);
            for i in 1..=19usize {
                let id = identity((200 + i) as u8);
                let Admission::Granted { token, .. } =
                    remote.admit(&id, &format!("R{i}"), &invite).await.unwrap()
                else {
                    panic!("admit failed");
                };
                guests.push(GuestRoom::start_with_tuning(remote.clone(), token, Some(true), tuning).unwrap());
            }

            let t0 = Instant::now();
            let mut bulk_tasks = Vec::new();
            for idx in 0..bulk_guests {
                let p = guests[idx].local_port;
                let slow_bps = if idx == 0 { slow_guest_bps } else { None };
                let expect = if slow_bps.is_some() { 256 * 1024 + 4 } else { bulk_bytes_each + 4 };
                let tag = if slow_bps.is_some() { *b"SLOW" } else { *b"BULK" };
                bulk_tasks.push(tokio::spawn(async move {
                    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, p)).await.unwrap();
                    let _ = s.set_nodelay(tuning.nodelay);
                    s.write_all(&tag).await.unwrap();
                    let mut got = 0usize;
                    let mut buf = vec![0u8; 8192];
                    while got < expect {
                        let n = s.read(&mut buf).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        got += n;
                        if let Some(bps) = slow_bps {
                            let delay = Duration::from_secs_f64(n as f64 / bps as f64);
                            tokio::time::sleep(delay).await;
                        }
                    }
                    got
                }));
            }

            let mut ping_tasks = Vec::new();
            for g in &guests[bulk_guests..] {
                let p = g.local_port;
                ping_tasks.push(tokio::spawn(async move {
                    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, p)).await.unwrap();
                    let _ = s.set_nodelay(tuning.nodelay);
                    let mut samples = Vec::with_capacity(40);
                    let payload = [0x42u8; 128];
                    let mut resp = [0u8; 128];
                    for _ in 0..40 {
                        let ts = Instant::now();
                        s.write_all(&payload).await.unwrap();
                        s.read_exact(&mut resp).await.unwrap();
                        samples.push(ts.elapsed().as_secs_f64() * 1000.0);
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    samples
                }));
            }

            let mut total_bulk_bytes = 0usize;
            for bt in bulk_tasks {
                total_bulk_bytes += bt.await.unwrap();
            }
            let mut all_rtts = Vec::new();
            for pt in ping_tasks {
                all_rtts.extend(pt.await.unwrap());
            }
            let elapsed_s = t0.elapsed().as_secs_f64().max(0.001);
            let fair_yields = host.scheduler.fair_yields();
            srv.abort();

            serde_json::json!({
                "scenario": scenario,
                "config": label,
                "round": round,
                "samples": all_rtts.len(),
                "rtt_p50_ms": pct(&mut all_rtts, 50.0),
                "rtt_p95_ms": pct(&mut all_rtts, 95.0),
                "rtt_p99_ms": pct(&mut all_rtts, 99.0),
                "rtt_max_ms": pct(&mut all_rtts, 100.0),
                "bulk_bytes_delivered": total_bulk_bytes,
                "elapsed_s": (elapsed_s * 1000.0).round() / 1000.0,
                "bulk_mib_s": (((total_bulk_bytes as f64) / (1024.0 * 1024.0) / elapsed_s) * 1000.0).round() / 1000.0,
                "fair_yields": fair_yields,
            })
        }

        let cfg_a = (
            "A_baseline_nagle_8k_unpaced",
            TransportTuning { nodelay: false, copy_buf_bytes: 8 * 1024, enable_fair_queue: false },
        );
        let cfg_b = (
            "B_nodelay_only_8k_unpaced",
            TransportTuning { nodelay: true, copy_buf_bytes: 8 * 1024, enable_fair_queue: false },
        );
        let cfg_c = (
            "C_nodelay_32k_unpaced",
            TransportTuning { nodelay: true, copy_buf_bytes: 32 * 1024, enable_fair_queue: false },
        );
        let cfg_d = (
            "D_nodelay_32k_sfq_targeted",
            TransportTuning { nodelay: true, copy_buf_bytes: 32 * 1024, enable_fair_queue: true },
        );

        let mut rows = Vec::new();
        // 1. 3 rounds of 20-player comparison (1x 2 MiB burst + 18 interactive)
        for round in 1..=3 {
            for (label, tuning) in [cfg_a, cfg_b, cfg_c, cfg_d] {
                rows.push(run_scenario("20p_isolated", label, round, tuning, 1, 2 * 1024 * 1024, None, None).await);
            }
        }
        // 2. 2 rounds of 20-player comparison under 4 MiB/s host upload cap
        for round in 1..=2 {
            for (label, tuning) in [cfg_a, cfg_c, cfg_d] {
                rows.push(run_scenario("20p_uplink_cap_4mibs", label, round, tuning, 1, 2 * 1024 * 1024, Some(4 * 1024 * 1024), None).await);
            }
        }
        // 3. 2 rounds of 20-player comparison with a sustained 100 KiB/s slow peer
        for round in 1..=2 {
            for (label, tuning) in [cfg_a, cfg_c, cfg_d] {
                rows.push(run_scenario("20p_slow_rx_100kibs", label, round, tuning, 1, 256 * 1024, None, Some(100 * 1024)).await);
            }
        }
        // 4. 2 rounds of 20-player comparison with 4 simultaneous 1 MiB bursts
        for round in 1..=2 {
            for (label, tuning) in [cfg_a, cfg_c, cfg_d] {
                rows.push(run_scenario("20p_4bulk_simultaneous", label, round, tuning, 4, 1024 * 1024, None, None).await);
            }
        }

        let report = serde_json::json!({
            "benchmark": "secure_room_r3_comprehensive_20p",
            "results": rows,
        });
        let out_path = std::env::var("TERRALINK_R3_FAIR_OUT").unwrap_or_else(|_| {
            std::env::temp_dir().join("Lanori-FairQueueBench.json").to_string_lossy().into_owned()
        });
        std::fs::write(&out_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
        println!("SAVED_R3_FAIR_BENCH={out_path}");
    }
}
