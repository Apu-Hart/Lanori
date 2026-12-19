use super::{AuthoritativeRoomController, RemoteRoom, Request, Roster, read_json, runtime, write_json};
use parking_lot::Mutex;
use rand_core::{OsRng, TryRngCore};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{self, MissedTickBehavior, timeout};
use tokio_rustls::server::TlsStream;

const PROBE_INTERVAL: Duration = Duration::from_millis(1050);
const TARGET_INTERVAL: Duration = Duration::from_secs(4);
const REJECT_WINDOW: Duration = Duration::from_millis(900);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(4);
const RESPONDER_TIMEOUT: Duration = Duration::from_millis(1200);
const RELAY_TIMEOUT: Duration = Duration::from_millis(1600);
const PROBE_TIMEOUT: Duration = Duration::from_millis(2400);
const SAMPLE_LIFETIME: Duration = Duration::from_secs(32);

type Samples = Arc<Mutex<BTreeMap<String, (Instant, Duration)>>>;

pub(super) async fn serve_responder(
    mut channel: TlsStream<TcpStream>,
    authority: &AuthoritativeRoomController,
    token: &str,
    mut stop: watch::Receiver<bool>,
) -> io::Result<()> {
    let registered = authority.open_rtt_responder(token);
    write_json(&mut channel, &registered.is_some()).await?;
    let Some((mut revoked, mut probes)) = registered else { return Ok(()) };
    tokio::select! {
        biased;
        _ = revoked.changed() => Ok(()),
        _ = stop.changed() => Ok(()),
        result = async {
            let mut unexpected = [0];
            loop {
                let reply = tokio::select! {
                    reply = probes.recv() => reply,
                    _ = channel.read(&mut unexpected) => return Ok(()),
                };
                let Some(reply) = reply else { return Ok(()) };
                if reply.is_closed() {
                    continue;
                }
                let nonce = OsRng.try_next_u64().map_err(|_| io::Error::other("RTT challenge unavailable"))?;
                timeout(RESPONDER_TIMEOUT, async {
                    channel.write_u64(nonce).await?;
                    channel.flush().await?;
                    if channel.read_u64().await? != nonce {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid RTT echo"));
                    }
                    Ok(())
                }).await??;
                let _ = reply.send(());
            }
        } => result,
    }
}

pub(super) async fn serve_source(
    mut channel: TlsStream<TcpStream>,
    authority: &AuthoritativeRoomController,
    token: &str,
    mut stop: watch::Receiver<bool>,
) -> io::Result<()> {
    let registered = authority.open_rtt_source(token);
    write_json(&mut channel, &registered.is_some()).await?;
    let Some((source, mut revoked, _slot)) = registered else { return Ok(()) };
    tokio::select! {
        biased;
        _ = revoked.changed() => Ok(()),
        _ = stop.changed() => Ok(()),
        result = async {
            loop {
                let target = read_json::<String>(&mut channel).await?;
                let started = time::Instant::now();
                let reachable = if let Some(reply) = authority.route_rtt_probe(&source, token, &target) {
                    matches!(timeout(RELAY_TIMEOUT, reply).await, Ok(Ok(())))
                } else {
                    false
                };
                timeout(PROBE_TIMEOUT, write_json(&mut channel, &reachable)).await??;
                if !reachable {
                    time::sleep_until(started + REJECT_WINDOW).await;
                }
            }
        } => result,
    }
}

pub(super) struct GuestMemberRtt {
    local_id: String,
    targets: watch::Sender<Vec<String>>,
    samples: Samples,
    task: JoinHandle<()>,
}

impl GuestMemberRtt {
    pub(super) fn start(
        remote: RemoteRoom, token: String, mut stop: watch::Receiver<bool>,
        roster: &Roster, local_id: &str,
    ) -> Self {
        let (targets, target_rx) = watch::channel(ordered_targets(roster, local_id));
        let samples = Samples::default();
        let measurements = samples.clone();
        let task = runtime().spawn(async move {
            tokio::select! {
                biased;
                _ = stop.changed() => {}
                _ = async {
                    tokio::join!(
                        run_responder(&remote, &token),
                        run_probes(&remote, &token, target_rx, measurements),
                    );
                } => {}
            }
        });
        Self { local_id: local_id.to_owned(), targets, samples, task }
    }

    pub(super) fn sync(&self, roster: &Roster) {
        let next = ordered_targets(roster, &self.local_id);
        if *self.targets.borrow() == next {
            return;
        }
        self.targets.send_replace(next);
        let next = self.targets.borrow();
        self.samples.lock().retain(|id, _| next.contains(id));
    }

    pub(super) fn milliseconds(&self) -> BTreeMap<String, f64> {
        self.samples.lock().iter().filter_map(|(id, (sampled, elapsed))| {
            (sampled.elapsed() <= SAMPLE_LIFETIME)
                .then(|| (id.clone(), elapsed.as_secs_f64() * 1000.0))
        }).collect()
    }
}

impl Drop for GuestMemberRtt {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn ordered_targets(roster: &Roster, local_id: &str) -> Vec<String> {
    let mut guests: Vec<_> = roster.members.iter().skip(1).map(|player| player.id.clone()).collect();
    let Some(local) = guests.iter().position(|id| id == local_id) else { return Vec::new() };
    // Start each guest at a different target so a new room doesn't probe one member in a burst
    guests.rotate_left(local + 1);
    guests.pop();
    guests
}

async fn run_responder(remote: &RemoteRoom, token: &str) {
    loop {
        let _: io::Result<()> = async {
            let mut channel = remote.open_flow(Request::RttResponder { token: token.to_owned() }).await?;
            loop {
                let nonce = channel.read_u64().await?;
                timeout(RESPONDER_TIMEOUT, async {
                    channel.write_u64(nonce).await?;
                    channel.flush().await
                }).await??;
            }
        }.await;
        time::sleep(RECONNECT_INTERVAL).await;
    }
}

fn next_target<'a>(targets: &'a [String], attempted: &HashMap<String, Instant>) -> Option<&'a String> {
    targets.iter().filter(|id| {
        attempted.get(*id).is_none_or(|last| last.elapsed() >= TARGET_INTERVAL)
    }).min_by_key(|id| attempted.get(*id).copied())
}

async fn run_probes(
    remote: &RemoteRoom, token: &str, mut targets: watch::Receiver<Vec<String>>, samples: Samples,
) {
    let mut attempted = HashMap::new();
    loop {
        if targets.borrow().is_empty() {
            if targets.changed().await.is_err() { return; }
            continue;
        }
        let session: io::Result<()> = async {
            let mut channel = remote.open_flow(Request::RttSource { token: token.to_owned() }).await?;
            let mut cadence = time::interval(PROBE_INTERVAL);
            cadence.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                cadence.tick().await;
                let target = {
                    let members = targets.borrow_and_update();
                    if members.is_empty() { return Ok(()) }
                    attempted.retain(|id, _| members.contains(id));
                    next_target(&members, &attempted).cloned()
                };
                let Some(target) = target else { continue };
                let started = Instant::now();
                attempted.insert(target.clone(), started);
                let acknowledged = timeout(PROBE_TIMEOUT, async {
                    write_json(&mut channel, &target).await?;
                    read_json::<bool>(&mut channel).await
                }).await??;
                let elapsed = started.elapsed();
                if acknowledged {
                    let current = targets.borrow();
                    if current.contains(&target) {
                        samples.lock().insert(target, (Instant::now(), elapsed));
                    }
                }
            }
        }.await;
        if session.is_err() {
            time::sleep(RECONNECT_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::LocalIdentity;
    use crate::mc::GameTarget;
    use crate::room_controller::{Admission, RoomConfig, MAX_ROOM_CAPACITY};
    use crate::secure_room::HostRoom;

    #[tokio::test]
    async fn member_rtt_waits_for_authenticated_target_and_stops_on_kick() {
        let host = HostRoom::start(
            RoomConfig { name: "Room RTT".into(), max_players: 4 },
            LocalIdentity::test_identity(110), "Host".into(), "test-network".into(), GameTarget::loopback(25565),
        ).unwrap();
        let invite = host.authority.offer();
        let remote = RemoteRoom::new(host.port, &invite).unwrap();
        let source = LocalIdentity::test_identity(111);
        let target = LocalIdentity::test_identity(112);
        let idle = LocalIdentity::test_identity(113);
        let Admission::Granted { token: source_token, .. } =
            remote.admit(&source, "Source", &invite).await.unwrap() else { panic!("source admission") };
        let Admission::Granted { token: target_token, roster } =
            remote.admit(&target, "Target", &invite).await.unwrap() else { panic!("target admission") };
        let Admission::Granted { token: idle_token, .. } =
            remote.admit(&idle, "Idle", &invite).await.unwrap() else { panic!("idle admission") };
        assert!(roster.member_rtt);
        assert!(remote.open_flow(Request::RttSource { token: "00".repeat(32) }).await.is_err());
        assert!(remote.open_flow(Request::RttResponder { token: "00".repeat(32) }).await.is_err());

        let mut requester = remote.open_flow(Request::RttSource { token: source_token.clone() }).await.unwrap();
        assert!(remote.open_flow(Request::RttSource { token: source_token }).await.is_err());
        let mut responder = remote.open_flow(Request::RttResponder { token: target_token.clone() }).await.unwrap();
        assert!(remote.open_flow(Request::RttResponder { token: target_token }).await.is_err());

        let simulated_delay = Duration::from_millis(45);
        let started = Instant::now();
        let (measured, ()) = tokio::join!(
            async {
                write_json(&mut requester, &target.public_key_hex).await.unwrap();
                timeout(PROBE_TIMEOUT, read_json::<bool>(&mut requester)).await.unwrap().unwrap()
            },
            async {
                let nonce = timeout(RESPONDER_TIMEOUT, responder.read_u64()).await.unwrap().unwrap();
                time::sleep(simulated_delay).await;
                responder.write_u64(nonce).await.unwrap();
                responder.flush().await.unwrap();
            },
        );
        assert!(measured && started.elapsed() >= simulated_delay);

        write_json(&mut requester, &target.public_key_hex).await.unwrap();
        assert!(!read_json::<bool>(&mut requester).await.unwrap());

        assert!(host.authority.kick(&target.public_key_hex));
        assert!(timeout(RESPONDER_TIMEOUT, responder.read_u64()).await.unwrap().is_err());
        let mut other = remote.open_flow(Request::RttSource { token: idle_token }).await.unwrap();
        write_json(&mut other, &target.public_key_hex).await.unwrap();
        assert!(!read_json::<bool>(&mut other).await.unwrap());
        assert!(host.authority.close_with_notice());
        assert!(timeout(RESPONDER_TIMEOUT, requester.read_u8()).await.unwrap().is_err());
    }

    #[test]
    fn member_rtt_prioritizes_unsampled_players_at_capacity() {
        let targets: Vec<_> = (0..MAX_ROOM_CAPACITY - 2).map(|index| index.to_string()).collect();
        let mut attempted = HashMap::new();
        for target in &targets {
            assert_eq!(next_target(&targets, &attempted), Some(target));
            attempted.insert(target.clone(), Instant::now());
        }
        assert_eq!(next_target(&targets, &attempted), None);
        let mut changed = targets;
        changed.push("new".into());
        assert_eq!(next_target(&changed, &attempted).map(String::as_str), Some("new"));
    }
}

