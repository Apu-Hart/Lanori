// End-to-end session encryption for player-relayed traffic.
//
// The room cipher derives one key per network from the shared secret, so
// every relay in the room can read (and rewrite) forwarded payloads. This
// module adds a payload-level envelope between the two endpoints of a
// conversation: relays forward the ciphertext untouched, and only the two
// peers holding the session keys can recover the data.
//
// Envelope layout inside the packet payload (room cipher still wraps it):
//   [0xE2][version][ciphertext][tag: 16B][seq: u64 LE]
// ring's open_in_place needs the tag directly behind the ciphertext, so the
// seq sits at the very end. The two-byte prefix and the seq are bound as
// AAD together with immutable routing fields, so a relay cannot rewrite
// the packet's source, destination or data semantics without failing the tag.
//
// Handshake: one X25519 ephemeral exchange per session, signed by a
// per-process Ed25519 identity key. HKDF-SHA256 derives two AES-256-GCM keys
// (one per direction) from the shared secret with the transcript as salt.
// Identities are pinned on first contact; a pinned peer presenting a
// different identity key is rejected. Pins and sessions are dropped when a
// peer is evicted, so an asymmetric restart re-handshakes instead of wedging.
//
// Identity pins use trust on first contact and persist for the room session
// across ordinary disconnects; a returning peer with the same identity key
// re-establishes an ephemeral session immediately, while an unexpected key
// change is rejected and flagged until explicitly re-trusted.

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("packet is too short. len: {0}")]
    PacketTooShort(usize),
    #[error("e2e session not found. peer: {0}")]
    SessionNotFound(u32),
    #[error("e2e session desynced, discarding. peer: {0}")]
    SessionStale(u32),
    #[error("e2e decryption failed")]
    DecryptionFailed,
    #[error("e2e encryption required. peer: {0}")]
    EncryptionRequired(u32),
    #[error("e2e peer {0} must initiate the next exchange")]
    PreferredInitiator(u32),
    #[error("e2e replay detected. seq: {0}")]
    Replay(u64),
    #[error("e2e encryption failed")]
    EncryptionFailed,
    #[error("e2e handshake rejected: {0}")]
    HandshakeRejected(&'static str),
}

#[cfg(feature = "wireguard")]
mod imp {
    use super::Error;
    use crate::{
        common::{global_ctx::ArcGlobalCtx, PeerId},
        peers::peer_rpc::PeerRpcManager,
        proto::{
            api::instance::{
                E2eIdentityAlert, E2ePeerTrustInfo, GetE2eStatusResponse, ResetE2eTrustResponse,
            },
            peer_rpc::{
                E2eHandshakeRequest, E2eHandshakeResponse, E2eSessionRpc,
                E2eSessionRpcClientFactory, E2eSessionRpcServer, RelayAuthAttestation,
            },
            rpc_types::{
                self,
                controller::{BaseController, Controller},
            },
        },
        tunnel::packet_def::{PacketType, ZCPacket},
    };
    use boringtun::x25519::{PublicKey, StaticSecret};
    use dashmap::{mapref::entry::Entry, DashMap};
    use ring::{
        aead::{self, Aad, LessSafeKey, Nonce, UnboundKey},
        digest, hkdf,
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair as _, UnparsedPublicKey, ED25519},
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        Arc, Mutex, Weak,
    };
    use std::time::{Duration, Instant};
    use tokio::sync::Semaphore;

    pub const ENVELOPE_MAGIC: u8 = 0xE2;
    pub const ENVELOPE_VERSION: u8 = 2;
    const ENVELOPE_PREFIX_LEN: usize = 2;
    // GCM tag (16) + seq (8); the tag must stay adjacent to the ciphertext
    // for ring's in-place open
    const TAIL_LEN: usize = 24;
    const ED25519_SIGNATURE_LEN: usize = 64;
    // fresh handshakes are also the concurrency guard: one attempt per peer
    // per interval, a lost RPC just waits for the next packet to retry
    const HANDSHAKE_RETRY_INTERVAL: Duration = Duration::from_secs(2);

    const HS_OFFER_LABEL: &[u8] = b"terracotta-e2e-hs1-offer";
    const HS_ACCEPT_LABEL: &[u8] = b"terracotta-e2e-hs1-accept";
    const RELAY_AUTH_LABEL: &[u8] = b"terracotta-relay-auth-v1";
    const HKDF_INFO_TO_INITIATOR: &[u8] = b"terracotta-e2e-key-to-initiator";
    const HKDF_INFO_TO_RESPONDER: &[u8] = b"terracotta-e2e-key-to-responder";
    // global cap on in-flight handshake offers this node processes; each peer
    // pair is already rate-limited by HANDSHAKE_RETRY_INTERVAL, this bounds a
    // malicious room from driving unbounded X25519+Ed25519 work per second
    const MAX_CONCURRENT_HANDSHAKES: usize = 16;
    // a session is rekeyed after this much time; seq stays far from the u64
    // ceiling in any realistic game session, so age is the rotation trigger
    const REKEY_AFTER_SECS: u64 = 3600;
    // hard memory bounds: sessions and pins are only removed on PeerRemoved,
    // so forged offers claiming bogus peer ids would otherwise accumulate one
    // entry each in both tables forever. at these caps an established room of
    // 256 players still fits; beyond that new offers are declined and retried
    // by the peer's next data packet
    const MAX_SESSIONS: usize = 1024;
    const MAX_PINNED_IDENTITIES: usize = 2048;
    // consecutive envelopes that fail to open before a session is considered
    // desynced and discarded, forcing a fresh handshake; bounds how long a
    // diverged key pair can silently eat traffic
    const MAX_CONSECUTIVE_DECRYPT_FAILURES: u32 = 8;

    struct NodeIdentity {
        key_pair: Ed25519KeyPair,
        public: [u8; 32],
    }

    static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

    fn write_new_file_durably(path: &Path, bytes: &[u8]) -> Result<(), String> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create directory {}: {e}",
                    parent.display()
                )
            })?;
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| format!("failed to create {}: {e}", path.display()))?;
        if let Err(e) = file.write_all(bytes).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(format!("failed to write/sync {}: {e}", path.display()));
        }
        Ok(())
    }

    impl NodeIdentity {
        fn new_random() -> Self {
            let rng = SystemRandom::new();
            let doc = Ed25519KeyPair::generate_pkcs8(&rng).expect("ed25519 key generation failed");
            let key_pair =
                Ed25519KeyPair::from_pkcs8(doc.as_ref()).expect("ed25519 pkcs8 parse failed");
            let public = key_pair
                .public_key()
                .as_ref()
                .try_into()
                .expect("ed25519 public key length");
            Self { key_pair, public }
        }

        // Load an existing persisted PKCS#8 Ed25519 identity key, or generate and
        // persist a new one ONLY when the file genuinely does not exist.
        // If the file exists but is corrupted, truncated, incompatible, or unreadable,
        // NEVER overwrite it or silently rotate the node's identity.
        fn load_or_create_checked(path: Option<&std::path::Path>) -> Result<Self, String> {
            let Some(path) = path else {
                return Ok(Self::new_random());
            };
            match std::fs::read(path) {
                Ok(doc) => {
                    let key_pair = Ed25519KeyPair::from_pkcs8(&doc).map_err(|e| {
                        let msg = format!(
                            "e2e identity key file {} is corrupted or incompatible PKCS#8 ({e}); file preserved untouched for manual recovery",
                            path.display()
                        );
                        tracing::error!(?path, err = %e, "e2e identity key file corrupted; refusing to overwrite or rotate identity");
                        msg
                    })?;
                    let public: [u8; 32] = key_pair
                        .public_key()
                        .as_ref()
                        .try_into()
                        .map_err(|_| {
                            let msg = format!(
                                "e2e identity key file {} has invalid public key length; file preserved untouched",
                                path.display()
                            );
                            tracing::error!(?path, "e2e identity key invalid public key length");
                            msg
                        })?;
                    Ok(Self { key_pair, public })
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let rng = SystemRandom::new();
                    let doc = Ed25519KeyPair::generate_pkcs8(&rng)
                        .expect("ed25519 key generation failed");
                    let key_pair = Ed25519KeyPair::from_pkcs8(doc.as_ref())
                        .expect("ed25519 pkcs8 parse failed");
                    write_new_file_durably(path, doc.as_ref()).map_err(|err| {
                        tracing::error!(?path, err = %err, "failed to persist newly generated e2e identity key; failing closed");
                        err
                    })?;
                    let public = key_pair
                        .public_key()
                        .as_ref()
                        .try_into()
                        .expect("ed25519 public key length");
                    Ok(Self { key_pair, public })
                }
                Err(e) => {
                    let msg = format!(
                        "e2e identity key file {} could not be read ({e}); file preserved untouched and identity rotation blocked",
                        path.display()
                    );
                    tracing::error!(?path, err = %e, "failed to read e2e identity key file; refusing to overwrite or rotate identity");
                    Err(msg)
                }
            }
        }

        fn public_key(&self) -> &[u8; 32] {
            &self.public
        }

        fn sign(&self, msg: &[u8]) -> Vec<u8> {
            self.key_pair.sign(msg).as_ref().to_vec()
        }
    }

    fn verify_signature(public: &[u8; 32], msg: &[u8], sig: &[u8]) -> bool {
        UnparsedPublicKey::new(&ED25519, public)
            .verify(msg, sig)
            .is_ok()
    }

    pub fn fingerprint_pubkey(public: &[u8; 32]) -> String {
        let hash = digest::digest(&digest::SHA256, public);
        let b = hash.as_ref();
        format!(
            "{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}",
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]
        )
    }

    fn encode_hex32(bytes: &[u8; 32]) -> String {
        let mut out = String::with_capacity(64);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{:02x}", b);
        }
        out
    }

    fn decode_hex32(text: &str) -> Option<[u8; 32]> {
        if text.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(out)
    }

    fn relay_auth_transcript(
        room_name: &str,
        peer_id: PeerId,
        authorized: bool,
        epoch: u64,
    ) -> Vec<u8> {
        let room_bytes = room_name.as_bytes();
        let mut t = Vec::with_capacity(RELAY_AUTH_LABEL.len() + 4 + room_bytes.len() + 4 + 1 + 8);
        t.extend_from_slice(RELAY_AUTH_LABEL);
        t.extend_from_slice(&(room_bytes.len() as u32).to_le_bytes());
        t.extend_from_slice(room_bytes);
        t.extend_from_slice(&peer_id.to_le_bytes());
        t.push(u8::from(authorized));
        t.extend_from_slice(&epoch.to_le_bytes());
        t
    }

    pub fn verify_relay_attestation(
        att: &RelayAuthAttestation,
        expected_room: &str,
        expected_peer_id: PeerId,
    ) -> Option<[u8; 32]> {
        if att.room_name != expected_room || att.peer_id != expected_peer_id {
            return None;
        }
        let pubkey: [u8; 32] = att.identity_pubkey.as_slice().try_into().ok()?;
        if att.signature.len() != ED25519_SIGNATURE_LEN {
            return None;
        }
        let transcript =
            relay_auth_transcript(&att.room_name, att.peer_id, att.authorized, att.epoch);
        if !verify_signature(&pubkey, &transcript, &att.signature) {
            return None;
        }
        Some(pubkey)
    }

    fn offer_transcript(
        initiator_peer_id: PeerId,
        initiator_eph: &[u8; 32],
        responder_peer_id: PeerId,
        attempt_id: u64,
    ) -> Vec<u8> {
        let mut t = Vec::with_capacity(HS_OFFER_LABEL.len() + 4 + 32 + 4 + 8);
        t.extend_from_slice(HS_OFFER_LABEL);
        t.extend_from_slice(&initiator_peer_id.to_le_bytes());
        t.extend_from_slice(initiator_eph);
        t.extend_from_slice(&responder_peer_id.to_le_bytes());
        t.extend_from_slice(&attempt_id.to_le_bytes());
        t
    }

    fn accept_transcript(
        responder_peer_id: PeerId,
        responder_eph: &[u8; 32],
        initiator_peer_id: PeerId,
        initiator_eph: &[u8; 32],
    ) -> Vec<u8> {
        let mut t = Vec::with_capacity(HS_ACCEPT_LABEL.len() + 4 + 32 + 4 + 32);
        t.extend_from_slice(HS_ACCEPT_LABEL);
        t.extend_from_slice(&responder_peer_id.to_le_bytes());
        t.extend_from_slice(responder_eph);
        t.extend_from_slice(&initiator_peer_id.to_le_bytes());
        t.extend_from_slice(initiator_eph);
        t
    }

    fn transcript_salt(
        initiator_peer_id: PeerId,
        initiator_eph: &[u8; 32],
        responder_peer_id: PeerId,
        responder_eph: &[u8; 32],
    ) -> Vec<u8> {
        let mut t = Vec::with_capacity(4 + 32 + 4 + 32);
        t.extend_from_slice(&initiator_peer_id.to_le_bytes());
        t.extend_from_slice(initiator_eph);
        t.extend_from_slice(&responder_peer_id.to_le_bytes());
        t.extend_from_slice(responder_eph);
        t
    }

    fn derive_direction_keys(
        shared: &[u8; 32],
        salt: &[u8],
    ) -> Result<([u8; 32], [u8; 32]), Error> {
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, salt);
        let prk = salt.extract(shared);
        let mut to_initiator = [0u8; 32];
        let mut to_responder = [0u8; 32];
        prk.expand(&[HKDF_INFO_TO_INITIATOR], hkdf::HKDF_SHA256)
            .map_err(|_| Error::HandshakeRejected("key derivation failed"))?
            .fill(&mut to_initiator)
            .map_err(|_| Error::HandshakeRejected("key derivation failed"))?;
        prk.expand(&[HKDF_INFO_TO_RESPONDER], hkdf::HKDF_SHA256)
            .map_err(|_| Error::HandshakeRejected("key derivation failed"))?
            .fill(&mut to_responder)
            .map_err(|_| Error::HandshakeRejected("key derivation failed"))?;
        Ok((to_initiator, to_responder))
    }

    // monotonic per-process offer counter: seeded from the unix clock so a
    // restart does not rewind below ids the responder may still remember,
    // then incremented per offer
    fn next_attempt_id(counter: &AtomicU64) -> u64 {
        let mut local = counter.load(Ordering::Relaxed);
        loop {
            let candidate = if local == 0 {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(1)
            } else {
                local + 1
            };
            match counter.compare_exchange(local, candidate, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return candidate,
                Err(actual) => local = actual,
            }
        }
    }

    #[derive(Default)]
    struct ReplayWindow {
        highest: u64,
        bitmap: u64,
    }

    impl ReplayWindow {
        fn check_and_insert(&mut self, seq: u64) -> bool {
            if seq > self.highest {
                let shift = (seq - self.highest).min(64);
                self.bitmap = if shift == 64 { 0 } else { self.bitmap << shift };
                self.bitmap |= 1;
                self.highest = seq;
                true
            } else {
                let offset = self.highest - seq;
                if offset >= 64 {
                    return false;
                }
                let mask = 1u64 << offset;
                if self.bitmap & mask != 0 {
                    return false;
                }
                self.bitmap |= mask;
                true
            }
        }
    }

    pub struct E2eSession {
        remote_peer_id: PeerId,
        // peer id of whoever ran the offer/accept exchange; when both sides
        // race, the session with the smaller initiator wins the slot
        initiator_peer_id: PeerId,
        established_at: Instant,
        seal_key: LessSafeKey,
        send_seq: AtomicU64,
        open_key: LessSafeKey,
        recv_window: Mutex<ReplayWindow>,
        // consecutive envelopes that failed to open; reset on any success.
        // a run of failures means the two ends hold different keys (a race
        // the arbitration failed to converge) and the session must be
        // discarded to force a fresh handshake instead of silently dropping
        // traffic until the age-based rekey
        consecutive_open_failures: AtomicU32,
    }

    impl E2eSession {
        fn seal(&self, msg: &mut ZCPacket) -> Result<(), Error> {
            let seq = self.send_seq.fetch_add(1, Ordering::Relaxed);
            let mut nonce_bytes = [0u8; aead::NONCE_LEN];
            nonce_bytes[4..].copy_from_slice(&seq.to_le_bytes());
            let aad = envelope_aad(msg, seq)?;

            let tag = self
                .seal_key
                .seal_in_place_separate_tag(
                    Nonce::assume_unique_for_key(nonce_bytes),
                    Aad::from(aad.as_slice()),
                    msg.mut_payload(),
                )
                .map_err(|_| Error::EncryptionFailed)?;

            let mut tail = [0u8; TAIL_LEN];
            tail[..16].copy_from_slice(tag.as_ref());
            tail[16..].copy_from_slice(&seq.to_le_bytes());
            msg.mut_inner().extend_from_slice(&tail);

            // the payload is the tail of the buffer at this point, so the
            // prefix goes in front of it with a split/join
            let payload_offset = msg.payload_offset();
            let body = msg.mut_inner().split_off(payload_offset);
            let inner = msg.mut_inner();
            inner.extend_from_slice(&[ENVELOPE_MAGIC, ENVELOPE_VERSION]);
            inner.extend_from_slice(&body);
            Ok(())
        }

        fn unseal(&self, msg: &mut ZCPacket) -> Result<(), Error> {
            let payload_len = msg.payload().len();
            if payload_len < ENVELOPE_PREFIX_LEN + TAIL_LEN {
                return Err(Error::PacketTooShort(payload_len));
            }

            let seq_bytes = {
                let payload = msg.payload();
                let mut seq_bytes = [0u8; 8];
                seq_bytes.copy_from_slice(&payload[payload_len - 8..]);
                seq_bytes
            };
            let seq = u64::from_le_bytes(seq_bytes);

            let aad = envelope_aad(msg, seq)?;
            let mut nonce_bytes = [0u8; aead::NONCE_LEN];
            nonce_bytes[4..].copy_from_slice(&seq_bytes);

            // the slice is ciphertext||tag (seq excluded), which is what
            // ring's open_in_place requires; on success the plaintext sits
            // right behind the two-byte prefix
            {
                let opened = self.open_key.open_in_place(
                    Nonce::assume_unique_for_key(nonce_bytes),
                    Aad::from(aad.as_slice()),
                    &mut msg.mut_payload()[ENVELOPE_PREFIX_LEN..payload_len - 8],
                );
                if opened.is_err() {
                    // a long run of failures means both ends hold different
                    // keys; kill the session so the next packet re-handshakes
                    // instead of dropping traffic until the age rekey
                    if self
                        .consecutive_open_failures
                        .fetch_add(1, Ordering::Relaxed)
                        + 1
                        >= MAX_CONSECUTIVE_DECRYPT_FAILURES
                    {
                        return Err(Error::SessionStale(self.remote_peer_id));
                    }
                    return Err(Error::DecryptionFailed);
                }
                self.consecutive_open_failures.store(0, Ordering::Relaxed);
            }

            // window after the tag: forged packets must not consume window
            // slots, replays fail here with a valid tag
            {
                let mut window = self.recv_window.lock().unwrap();
                if !window.check_and_insert(seq) {
                    return Err(Error::Replay(seq));
                }
            }

            let plaintext_len = payload_len - ENVELOPE_PREFIX_LEN - TAIL_LEN;
            let payload_offset = msg.payload_offset();
            let inner = msg.mut_inner();
            let old_len = inner.len();
            inner.copy_within(
                payload_offset + ENVELOPE_PREFIX_LEN
                    ..payload_offset + ENVELOPE_PREFIX_LEN + plaintext_len,
                payload_offset,
            );
            inner.truncate(old_len - ENVELOPE_PREFIX_LEN - TAIL_LEN);
            Ok(())
        }
    }

    fn envelope_aad(msg: &ZCPacket, seq: u64) -> Result<[u8; 24], Error> {
        let hdr = msg
            .peer_manager_header()
            .ok_or(Error::PacketTooShort(msg.buf_len()))?;
        let mut aad = [0u8; 24];
        aad[..2].copy_from_slice(&[ENVELOPE_MAGIC, ENVELOPE_VERSION]);
        aad[2..10].copy_from_slice(&seq.to_le_bytes());
        aad[10..14].copy_from_slice(&hdr.from_peer_id.get().to_le_bytes());
        aad[14..18].copy_from_slice(&hdr.to_peer_id.get().to_le_bytes());
        aad[18] = hdr.packet_type;
        // Room encryption and latency routing may change these two bits in transit.
        aad[19] = hdr.flags & !0b0000_0011;
        aad[20..24].copy_from_slice(&hdr.len.get().to_le_bytes());
        Ok(aad)
    }

    fn make_session(
        remote_peer_id: PeerId,
        initiator_peer_id: PeerId,
        to_initiator: [u8; 32],
        to_responder: [u8; 32],
        my_peer_id: PeerId,
    ) -> Arc<E2eSession> {
        let (seal_key, open_key) = if my_peer_id == initiator_peer_id {
            (to_responder, to_initiator)
        } else {
            (to_initiator, to_responder)
        };
        Arc::new(E2eSession {
            remote_peer_id,
            initiator_peer_id,
            established_at: Instant::now(),
            seal_key: LessSafeKey::new(
                UnboundKey::new(&aead::AES_256_GCM, &seal_key).expect("valid aes-256 key"),
            ),
            send_seq: AtomicU64::new(1),
            open_key: LessSafeKey::new(
                UnboundKey::new(&aead::AES_256_GCM, &open_key).expect("valid aes-256 key"),
            ),
            recv_window: Mutex::new(ReplayWindow::default()),
            consecutive_open_failures: AtomicU32::new(0),
        })
    }

    #[derive(Clone)]
    struct PeerPinRecord {
        identity: [u8; 32],
        disconnected: bool,
        endpoint_hint: Option<String>,
    }

    type PersistedTrustMap = BTreeMap<String, BTreeMap<String, String>>;

    const TRUST_FILE_SCHEMA_VERSION: u64 = 2;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum TrustLoadOutcome {
        Missing,
        Loaded(PersistedTrustMap),
        Corrupted(String),
        Unreadable(String),
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum TrustStoreHealth {
        Healthy,
        Corrupted(String),
        Unreadable(String),
        WriteFailed(String),
    }

    impl TrustStoreHealth {
        fn error_message(&self) -> Option<&str> {
            match self {
                TrustStoreHealth::Healthy => None,
                TrustStoreHealth::Corrupted(m)
                | TrustStoreHealth::Unreadable(m)
                | TrustStoreHealth::WriteFailed(m) => Some(m.as_str()),
            }
        }

        fn blocks_tofu_and_overwrite(&self) -> bool {
            matches!(
                self,
                TrustStoreHealth::Corrupted(_) | TrustStoreHealth::Unreadable(_)
            )
        }

        fn alert_reason(&self) -> &'static str {
            match self {
                TrustStoreHealth::Healthy => "",
                TrustStoreHealth::Corrupted(_) => "trust_store_corrupted",
                TrustStoreHealth::Unreadable(_) => "trust_store_unreadable",
                TrustStoreHealth::WriteFailed(_) => "trust_store_write_failed",
            }
        }
    }

    fn parse_rooms_object(
        rooms_obj: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<PersistedTrustMap, String> {
        let mut out: PersistedTrustMap = BTreeMap::new();
        for (room, peers_val) in rooms_obj {
            let Some(peers_obj) = peers_val.as_object() else {
                return Err(format!("room entry '{}' is not a JSON object", room));
            };
            let mut room_map = BTreeMap::new();
            for (endpoint, hex_val) in peers_obj {
                let Some(hex_str) = hex_val.as_str() else {
                    return Err(format!(
                        "endpoint '{}' in room '{}' is not a hex string",
                        endpoint, room
                    ));
                };
                if decode_hex32(hex_str).is_none() {
                    return Err(format!(
                        "endpoint '{}' in room '{}' has invalid 32-byte hex key",
                        endpoint, room
                    ));
                }
                room_map.insert(endpoint.clone(), hex_str.to_string());
            }
            out.insert(room.clone(), room_map);
        }
        Ok(out)
    }

    fn load_trust_file_checked(path: &Path) -> TrustLoadOutcome {
        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return TrustLoadOutcome::Missing;
            }
            Err(e) => {
                return TrustLoadOutcome::Unreadable(format!(
                    "failed to read e2e trust file {}: {e}",
                    path.display()
                ));
            }
        };
        if raw.trim().is_empty() {
            return TrustLoadOutcome::Corrupted(format!(
                "e2e trust file {} is empty/truncated",
                path.display()
            ));
        }
        let val: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                return TrustLoadOutcome::Corrupted(format!(
                    "e2e trust file {} contains invalid JSON: {e}",
                    path.display()
                ));
            }
        };
        let Some(obj) = val.as_object() else {
            return TrustLoadOutcome::Corrupted(format!(
                "e2e trust file {} root is not a JSON object",
                path.display()
            ));
        };
        if let Some(version_val) = obj.get("version") {
            let Some(version) = version_val.as_u64() else {
                return TrustLoadOutcome::Corrupted(format!(
                    "e2e trust file {} has non-integer version",
                    path.display()
                ));
            };
            if version != TRUST_FILE_SCHEMA_VERSION {
                return TrustLoadOutcome::Corrupted(format!(
                    "e2e trust file {} has unsupported schema version {version}",
                    path.display()
                ));
            }
            let Some(rooms_obj) = obj.get("rooms").and_then(|v| v.as_object()) else {
                return TrustLoadOutcome::Corrupted(format!(
                    "e2e trust file {} missing valid 'rooms' object",
                    path.display()
                ));
            };
            match parse_rooms_object(rooms_obj) {
                Ok(map) => TrustLoadOutcome::Loaded(map),
                Err(reason) => TrustLoadOutcome::Corrupted(format!(
                    "e2e trust file {} schema error: {reason}",
                    path.display()
                )),
            }
        } else {
            // Backward-compatible legacy v1 flat map: { "<room>": { "<endpoint>": "<64-hex>" } }
            match parse_rooms_object(obj) {
                Ok(map) => TrustLoadOutcome::Loaded(map),
                Err(reason) => TrustLoadOutcome::Corrupted(format!(
                    "e2e trust file {} legacy schema error: {reason}",
                    path.display()
                )),
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct TrustSaveError {
        status: &'static str,
        message: String,
    }

    #[cfg(test)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum SaveTrustFault {
        None,
        TempCreateFail,
        WriteSyncFail,
        ReplaceFail,
    }

    fn save_trust_file_checked_with_fault(
        path: &Path,
        map: &PersistedTrustMap,
        #[cfg(test)] fault: SaveTrustFault,
    ) -> Result<(), TrustSaveError> {
        let payload = serde_json::json!({
            "version": TRUST_FILE_SCHEMA_VERSION,
            "rooms": map,
        });
        let json = serde_json::to_string_pretty(&payload).map_err(|e| TrustSaveError {
            status: "trust_store_write_failed",
            message: format!("failed to serialize e2e trust file: {e}"),
        })?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| TrustSaveError {
                status: "trust_store_temp_create_failed",
                message: format!("failed to create directory {}: {e}", parent.display()),
            })?;
        }
        #[cfg(test)]
        if fault == SaveTrustFault::TempCreateFail {
            return Err(TrustSaveError {
                status: "trust_store_temp_create_failed",
                message: "injected temp file creation failure".to_string(),
            });
        }
        let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("e2e-trust.json");
        let tmp_name = format!("{}.{}.{}.tmp", file_name, std::process::id(), seq);
        let tmp = path.with_file_name(tmp_name);
        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|e| TrustSaveError {
                    status: "trust_store_temp_create_failed",
                    message: format!("failed to create temp trust file {}: {e}", tmp.display()),
                })?;
            #[cfg(test)]
            if fault == SaveTrustFault::WriteSyncFail {
                drop(file);
                let _ = std::fs::remove_file(&tmp);
                return Err(TrustSaveError {
                    status: "trust_store_write_failed",
                    message: "injected temp file write/sync failure".to_string(),
                });
            }
            if let Err(e) = file.write_all(json.as_bytes()).and_then(|_| file.sync_all()) {
                drop(file);
                let _ = std::fs::remove_file(&tmp);
                return Err(TrustSaveError {
                    status: "trust_store_write_failed",
                    message: format!("failed to write/sync temp trust file {}: {e}", tmp.display()),
                });
            }
        }
        #[cfg(test)]
        if fault == SaveTrustFault::ReplaceFail {
            let _ = std::fs::remove_file(&tmp);
            return Err(TrustSaveError {
                status: "trust_store_replace_failed",
                message: "injected Windows target replace/rename failure".to_string(),
            });
        }
        // Replace target via same-directory rename (MoveFileExW REPLACE_EXISTING on Windows).
        // Note: on Windows rename can still fail if another process locks the target or
        // permissions forbid replacement; in that case remove the temp file and report Err
        // instead of falling back to non-atomic overwrite or silently claiming success.
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(TrustSaveError {
                status: "trust_store_replace_failed",
                message: format!("failed to replace e2e trust file {}: {e}", path.display()),
            });
        }
        Ok(())
    }

    fn save_trust_file_checked(path: &Path, map: &PersistedTrustMap) -> Result<(), String> {
        #[cfg(test)]
        let res = save_trust_file_checked_with_fault(path, map, SaveTrustFault::None);
        #[cfg(not(test))]
        let res = save_trust_file_checked_with_fault(path, map);
        res.map_err(|e| e.message)
    }

    pub struct E2eCore {
        my_peer_id: PeerId,
        // pins are scoped per room: the same process can join several rooms
        // (foreign networks), and a pin learned in one room must not reject
        // or bless an identity in another
        network_name: String,
        identity: Result<NodeIdentity, String>,
        sessions: DashMap<PeerId, Arc<E2eSession>>,
        handshake_state: Mutex<()>,
        // key: (room network name, peer id) — sticky across disconnects so a
        // brief outage cannot silently rebind a PeerId to a strange key
        pinned_identity: DashMap<(String, PeerId), PeerPinRecord>,
        // optional endpoint hint (e.g. room IPv4) learned from route info
        endpoint_hints: DashMap<PeerId, String>,
        // optional persisted room-scoped endpoint trust store
        trust_file: Option<PathBuf>,
        trust_io_lock: Mutex<()>,
        trust_store_health: Mutex<TrustStoreHealth>,
        endpoint_pins: DashMap<(String, String), [u8; 32]>,
        // identity-change alerts surfaced to Terracotta/CLI for user review
        identity_alerts: DashMap<PeerId, E2eIdentityAlert>,
        // highest attempt_id accepted per claiming peer for the CURRENT
        // exchange: a re-offer from the same identity with an older attempt
        // is a stale retry and must not replace the pinned state
        last_offer_attempt: DashMap<PeerId, u64>,
        // destinations with an initiator exchange in flight (initiate side);
        // prevents two concurrent attempts toward the same responder
        in_flight_offers: DashMap<PeerId, u64>,
        // monotonic per-process offer counter, time-seeded at first use
        attempt_counter: AtomicU64,
        handshake_permits: Arc<Semaphore>,
        rekey_after: Duration,
        // test hook to shrink the table caps without spawning 1024 peers
        #[cfg(test)]
        max_sessions_override: std::sync::Mutex<Option<usize>>,
        #[cfg(test)]
        save_trust_fault: std::sync::Mutex<SaveTrustFault>,
        #[cfg(test)]
        before_trust_disk_write_hook: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    }

    #[cfg(test)]
    impl E2eCore {
        fn effective_max_sessions(&self) -> usize {
            self.max_sessions_override
                .lock()
                .unwrap()
                .unwrap_or(MAX_SESSIONS)
        }

        fn set_session_cap(&self, cap: Option<usize>) {
            *self.max_sessions_override.lock().unwrap() = cap;
        }

        fn set_save_trust_fault(&self, fault: SaveTrustFault) {
            *self.save_trust_fault.lock().unwrap() = fault;
        }
    }

    impl E2eCore {
        pub fn new(my_peer_id: PeerId, network_name: String) -> Self {
            let identity_path = std::env::var("ET_TERRACOTTA_E2E_IDENTITY_FILE")
                .ok()
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            let trust_path = std::env::var("ET_TERRACOTTA_E2E_TRUST_FILE")
                .ok()
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            Self::new_with_paths(my_peer_id, network_name, identity_path, trust_path)
        }

        pub fn new_with_paths(
            my_peer_id: PeerId,
            network_name: String,
            identity_path: Option<PathBuf>,
            trust_file: Option<PathBuf>,
        ) -> Self {
            let endpoint_pins = DashMap::new();
            let mut initial_trust_health = TrustStoreHealth::Healthy;
            if let Some(path) = trust_file.as_deref() {
                match load_trust_file_checked(path) {
                    TrustLoadOutcome::Missing => {}
                    TrustLoadOutcome::Loaded(map) => {
                        for (room, peers) in map {
                            for (endpoint, hex_key) in peers {
                                if let Some(key) = decode_hex32(&hex_key) {
                                    endpoint_pins.insert((room.clone(), endpoint), key);
                                }
                            }
                        }
                    }
                    TrustLoadOutcome::Corrupted(msg) => {
                        tracing::error!(
                            ?path,
                            err = %msg,
                            "e2e trust file is corrupted; preserving file untouched and blocking automatic TOFU"
                        );
                        initial_trust_health = TrustStoreHealth::Corrupted(msg);
                    }
                    TrustLoadOutcome::Unreadable(msg) => {
                        tracing::error!(
                            ?path,
                            err = %msg,
                            "e2e trust file is unreadable; preserving file untouched and blocking automatic TOFU"
                        );
                        initial_trust_health = TrustStoreHealth::Unreadable(msg);
                    }
                }
            }
            Self {
                my_peer_id,
                network_name,
                identity: NodeIdentity::load_or_create_checked(identity_path.as_deref()),
                sessions: DashMap::new(),
                handshake_state: Mutex::new(()),
                pinned_identity: DashMap::new(),
                endpoint_hints: DashMap::new(),
                trust_file,
                trust_io_lock: Mutex::new(()),
                trust_store_health: Mutex::new(initial_trust_health),
                endpoint_pins,
                identity_alerts: DashMap::new(),
                last_offer_attempt: DashMap::new(),
                in_flight_offers: DashMap::new(),
                attempt_counter: AtomicU64::new(0),
                handshake_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_HANDSHAKES)),
                rekey_after: Duration::from_secs(REKEY_AFTER_SECS),
                #[cfg(test)]
                max_sessions_override: std::sync::Mutex::new(None),
                #[cfg(test)]
                save_trust_fault: std::sync::Mutex::new(SaveTrustFault::None),
                #[cfg(test)]
                before_trust_disk_write_hook: std::sync::Mutex::new(None),
            }
        }

        #[cfg(test)]
        pub fn set_before_trust_disk_write_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
            *self.before_trust_disk_write_hook.lock().unwrap() = hook;
        }

        pub fn identity_error(&self) -> Option<&str> {
            self.identity.as_ref().err().map(|s| s.as_str())
        }

        pub fn trust_store_error(&self) -> Option<String> {
            self.trust_store_health
                .lock()
                .unwrap()
                .error_message()
                .map(|s| s.to_string())
        }

        fn require_healthy_identity(&self) -> Result<&NodeIdentity, Error> {
            match &self.identity {
                Ok(id) => Ok(id),
                Err(_) => Err(Error::HandshakeRejected(
                    "local e2e identity key unavailable or corrupted",
                )),
            }
        }

        pub fn local_identity_fingerprint(&self) -> String {
            match &self.identity {
                Ok(id) => fingerprint_pubkey(id.public_key()),
                Err(_) => String::new(),
            }
        }

        pub fn sign_relay_attestation(&self, authorized: bool, epoch: u64) -> RelayAuthAttestation {
            let Ok(id) = &self.identity else {
                tracing::error!(
                    peer = self.my_peer_id,
                    "refusing to sign relay attestation because local e2e identity key is unavailable"
                );
                return RelayAuthAttestation {
                    authorized: false,
                    room_name: self.network_name.clone(),
                    peer_id: self.my_peer_id,
                    epoch,
                    identity_pubkey: Vec::new(),
                    signature: Vec::new(),
                };
            };
            let transcript =
                relay_auth_transcript(&self.network_name, self.my_peer_id, authorized, epoch);
            let signature = id.sign(&transcript);
            RelayAuthAttestation {
                authorized,
                room_name: self.network_name.clone(),
                peer_id: self.my_peer_id,
                epoch,
                identity_pubkey: id.public_key().to_vec(),
                signature,
            }
        }

        /// Synchronizes peer endpoint hints and persisted endpoint pins under
        /// `handshake_state` so routing updates can never interleave with
        /// `reset_trust()`, `handle_offer()`, `accept_response()`, or disconnect.
        ///
        /// Lock order (strictly acyclic):
        ///   `handshake_state` -> `trust_io_lock` -> `trust_store_health`.
        /// DashMap guards are always dropped before acquiring any other lock or I/O.
        pub fn record_peer_endpoint(&self, peer_id: PeerId, endpoint_hint: String) {
            if peer_id == 0 || peer_id == self.my_peer_id || endpoint_hint.is_empty() {
                return;
            }
            let _state = self.handshake_state.lock().unwrap();
            self.endpoint_hints.insert(peer_id, endpoint_hint.clone());
            let pin_key = (self.network_name.clone(), peer_id);
            let Some((id, existing_ep)) = self
                .pinned_identity
                .get(&pin_key)
                .map(|pin| (pin.identity, pin.endpoint_hint.clone()))
            else {
                return;
            };
            if existing_ep.as_deref() == Some(endpoint_hint.as_str()) {
                return;
            }

            if self.trust_file.is_some() {
                let health = self.trust_store_health.lock().unwrap().clone();
                if health.blocks_tofu_and_overwrite() {
                    tracing::error!(
                        peer_id,
                        endpoint = %endpoint_hint,
                        reason = health.alert_reason(),
                        "revoking session because e2e trust store is corrupted or unreadable"
                    );
                    self.sessions.remove(&peer_id);
                    self.in_flight_offers.remove(&peer_id);
                    self.pinned_identity.remove(&pin_key);
                    self.identity_alerts.insert(
                        peer_id,
                        E2eIdentityAlert {
                            peer_id,
                            endpoint_hint,
                            expected_fingerprint: String::new(),
                            observed_fingerprint: fingerprint_pubkey(&id),
                            reason: health.alert_reason().to_string(),
                        },
                    );
                    return;
                }

                let ep_key = (self.network_name.clone(), endpoint_hint.clone());
                if let Some(expected) = self.endpoint_pins.get(&ep_key).map(|v| *v) {
                    if expected != id {
                        tracing::warn!(
                            peer_id,
                            endpoint = %endpoint_hint,
                            expected = %fingerprint_pubkey(&expected),
                            observed = %fingerprint_pubkey(&id),
                            "e2e peer identity changed after endpoint resolved; revoking session"
                        );
                        self.sessions.remove(&peer_id);
                        self.in_flight_offers.remove(&peer_id);
                        self.pinned_identity.remove(&pin_key);
                        self.identity_alerts.insert(
                            peer_id,
                            E2eIdentityAlert {
                                peer_id,
                                endpoint_hint,
                                expected_fingerprint: fingerprint_pubkey(&expected),
                                observed_fingerprint: fingerprint_pubkey(&id),
                                reason: "persisted_endpoint_key_changed".to_string(),
                            },
                        );
                        return;
                    }
                } else {
                    // Disk-first transactional TOFU pin: persist candidate snapshot BEFORE
                    // mutating `endpoint_pins` in memory so failed writes never leak pins.
                    let mut candidate_room_entries = self.snapshot_room_endpoint_pins();
                    candidate_room_entries.insert(endpoint_hint.clone(), encode_hex32(&id));
                    if let Err(err) = self.persist_room_pins_snapshot(&candidate_room_entries) {
                        tracing::error!(
                            peer_id,
                            endpoint = %endpoint_hint,
                            status = err.status,
                            err = %err.message,
                            "failed to persist e2e endpoint trust pin after endpoint resolved; revoking unpersisted session"
                        );
                        self.sessions.remove(&peer_id);
                        self.in_flight_offers.remove(&peer_id);
                        self.pinned_identity.remove(&pin_key);
                        self.identity_alerts.insert(
                            peer_id,
                            E2eIdentityAlert {
                                peer_id,
                                endpoint_hint,
                                expected_fingerprint: String::new(),
                                observed_fingerprint: fingerprint_pubkey(&id),
                                reason: "trust_store_write_failed".to_string(),
                            },
                        );
                        return;
                    }
                    self.endpoint_pins.insert(ep_key, id);
                }
            }

            if let Some(mut pin) = self.pinned_identity.get_mut(&pin_key) {
                pin.endpoint_hint = Some(endpoint_hint);
            }
        }

        fn snapshot_room_endpoint_pins(&self) -> BTreeMap<String, String> {
            let mut room_entries = BTreeMap::new();
            for entry in self.endpoint_pins.iter() {
                if entry.key().0 == self.network_name {
                    room_entries.insert(entry.key().1.clone(), encode_hex32(entry.value()));
                }
            }
            room_entries
        }

        fn persist_room_pins_snapshot(
            &self,
            candidate_room_entries: &BTreeMap<String, String>,
        ) -> Result<(), TrustSaveError> {
            let Some(path) = self.trust_file.as_deref() else {
                return Ok(());
            };
            let _io_guard = self.trust_io_lock.lock().unwrap();
            {
                let health = self.trust_store_health.lock().unwrap();
                if health.blocks_tofu_and_overwrite() {
                    let status = match *health {
                        TrustStoreHealth::Corrupted(_) => "trust_store_corrupted",
                        TrustStoreHealth::Unreadable(_) => "trust_store_unreadable",
                        _ => "trust_store_corrupted",
                    };
                    let msg = health
                        .error_message()
                        .unwrap_or("e2e trust store corrupted or unreadable")
                        .to_string();
                    tracing::error!(?path, err = %msg, "refusing to overwrite corrupted/unreadable e2e trust file");
                    return Err(TrustSaveError { status, message: msg });
                }
            }
            let mut merged = match load_trust_file_checked(path) {
                TrustLoadOutcome::Missing => PersistedTrustMap::new(),
                TrustLoadOutcome::Loaded(map) => map,
                TrustLoadOutcome::Corrupted(msg) => {
                    tracing::error!(?path, err = %msg, "e2e trust file became corrupted on disk; refusing to overwrite");
                    *self.trust_store_health.lock().unwrap() =
                        TrustStoreHealth::Corrupted(msg.clone());
                    return Err(TrustSaveError {
                        status: "trust_store_corrupted",
                        message: msg,
                    });
                }
                TrustLoadOutcome::Unreadable(msg) => {
                    tracing::error!(?path, err = %msg, "e2e trust file became unreadable on disk; refusing to overwrite");
                    *self.trust_store_health.lock().unwrap() =
                        TrustStoreHealth::Unreadable(msg.clone());
                    return Err(TrustSaveError {
                        status: "trust_store_unreadable",
                        message: msg,
                    });
                }
            };
            if candidate_room_entries.is_empty() {
                merged.remove(&self.network_name);
            } else {
                merged.insert(self.network_name.clone(), candidate_room_entries.clone());
            }
            #[cfg(test)]
            {
                let hook = self.before_trust_disk_write_hook.lock().unwrap().clone();
                if let Some(cb) = hook {
                    cb();
                }
            }
            #[cfg(test)]
            let save_res = {
                let fault = *self.save_trust_fault.lock().unwrap();
                save_trust_file_checked_with_fault(path, &merged, fault)
            };
            #[cfg(not(test))]
            let save_res = save_trust_file_checked_with_fault(path, &merged);

            match save_res {
                Ok(()) => {
                    let mut health = self.trust_store_health.lock().unwrap();
                    if matches!(*health, TrustStoreHealth::WriteFailed(_)) {
                        *health = TrustStoreHealth::Healthy;
                    }
                    Ok(())
                }
                Err(err) => {
                    tracing::error!(?path, status = err.status, err = %err.message, "failed to save e2e trust file");
                    *self.trust_store_health.lock().unwrap() =
                        TrustStoreHealth::WriteFailed(err.message.clone());
                    Err(err)
                }
            }
        }

        pub fn verify_pinned_identity_if_known(&self, peer_id: PeerId, identity: &[u8; 32]) -> bool {
            let key = (self.network_name.clone(), peer_id);
            match self.pinned_identity.get(&key) {
                Some(pin) => pin.identity == *identity,
                None => true,
            }
        }

        pub fn get_e2e_status(&self) -> GetE2eStatusResponse {
            let _state = self.handshake_state.lock().unwrap();
            let mut peers: Vec<E2ePeerTrustInfo> = self
                .pinned_identity
                .iter()
                .filter(|entry| entry.key().0 == self.network_name)
                .map(|entry| {
                    let peer_id = entry.key().1;
                    let rec = entry.value();
                    E2ePeerTrustInfo {
                        peer_id,
                        identity_fingerprint: fingerprint_pubkey(&rec.identity),
                        has_active_session: self.sessions.contains_key(&peer_id),
                        disconnected: rec.disconnected,
                        endpoint_hint: rec.endpoint_hint.clone().unwrap_or_default(),
                    }
                })
                .collect();
            peers.sort_by_key(|p| p.peer_id);
            let mut alerts: Vec<E2eIdentityAlert> = self
                .identity_alerts
                .iter()
                .map(|entry| entry.value().clone())
                .collect();
            alerts.sort_by_key(|a| a.peer_id);
            let identity_error = self.identity_error().unwrap_or_default().to_string();
            let trust_store_error = self.trust_store_error().unwrap_or_default();
            if !identity_error.is_empty() {
                alerts.push(E2eIdentityAlert {
                    peer_id: 0,
                    endpoint_hint: String::new(),
                    expected_fingerprint: String::new(),
                    observed_fingerprint: String::new(),
                    reason: "local_identity_key_error".to_string(),
                });
            }
            if !trust_store_error.is_empty()
                && !alerts
                    .iter()
                    .any(|a| a.reason.starts_with("trust_store_"))
            {
                let reason = self
                    .trust_store_health
                    .lock()
                    .unwrap()
                    .alert_reason()
                    .to_string();
                alerts.push(E2eIdentityAlert {
                    peer_id: 0,
                    endpoint_hint: String::new(),
                    expected_fingerprint: String::new(),
                    observed_fingerprint: String::new(),
                    reason,
                });
            }
            GetE2eStatusResponse {
                local_identity_fingerprint: self.local_identity_fingerprint(),
                room_name: self.network_name.clone(),
                peers,
                alerts,
                identity_error,
                trust_store_error,
            }
        }

        /// Transactional trust reset: validate inputs & store health, prepare the
        /// candidate disk trust snapshot, persist to disk FIRST (before mutating
        /// any live in-memory pins/sessions/alerts), and commit in-memory state
        /// ONLY after persistence succeeds. On any persistence failure, live
        /// trusted state remains intact and `ok == false` is returned.
        pub fn reset_trust(
            &self,
            peer_id: Option<PeerId>,
            endpoint_hint: Option<&str>,
            clear_room: bool,
        ) -> ResetE2eTrustResponse {
            let _state = self.handshake_state.lock().unwrap();
            let ep_clean = endpoint_hint.map(|s| s.trim()).filter(|s| !s.is_empty());
            if !clear_room && peer_id.is_none() && ep_clean.is_none() {
                return ResetE2eTrustResponse {
                    cleared: false,
                    cleared_count: 0,
                    ok: false,
                    status: "invalid_argument".to_string(),
                    error: "must specify peer_id, endpoint_hint, or clear_room".to_string(),
                    persisted: false,
                };
            }
            if self.trust_file.is_some() {
                let health = self.trust_store_health.lock().unwrap().clone();
                if health.blocks_tofu_and_overwrite() {
                    let status = match health {
                        TrustStoreHealth::Corrupted(_) => "trust_store_corrupted",
                        TrustStoreHealth::Unreadable(_) => "trust_store_unreadable",
                        _ => "trust_store_corrupted",
                    };
                    let err = health
                        .error_message()
                        .unwrap_or("e2e trust file is corrupted or unreadable")
                        .to_string();
                    tracing::error!(
                        room = %self.network_name,
                        status,
                        err = %err,
                        "refusing to reset/overwrite corrupted or unreadable e2e trust file; inspect or remove it manually"
                    );
                    return ResetE2eTrustResponse {
                        cleared: false,
                        cleared_count: 0,
                        ok: false,
                        status: status.to_string(),
                        error: err,
                        persisted: false,
                    };
                }
            }

            // Step 1: Plan exact targets without mutating live memory yet.
            let mut target_endpoints: BTreeSet<String> = BTreeSet::new();
            let mut target_pids: BTreeSet<PeerId> = BTreeSet::new();
            let mut will_change_disk = false;
            let mut planned_changes = 0u32;

            if clear_room {
                planned_changes += self.sessions.len() as u32;
                planned_changes += self.identity_alerts.len() as u32;
                for entry in self.pinned_identity.iter() {
                    if entry.key().0 == self.network_name {
                        planned_changes += 1;
                    }
                }
                for entry in self.endpoint_pins.iter() {
                    if entry.key().0 == self.network_name {
                        target_endpoints.insert(entry.key().1.clone());
                        planned_changes += 1;
                        will_change_disk = true;
                    }
                }
            } else {
                if let Some(pid) = peer_id {
                    target_pids.insert(pid);
                    if self.sessions.contains_key(&pid) {
                        planned_changes += 1;
                    }
                    if self.identity_alerts.contains_key(&pid) {
                        planned_changes += 1;
                    }
                    let mut linked_ep = self.endpoint_hints.get(&pid).map(|v| v.clone());
                    if let Some(rec) = self
                        .pinned_identity
                        .get(&(self.network_name.clone(), pid))
                    {
                        planned_changes += 1;
                        if linked_ep.is_none() {
                            linked_ep = rec.endpoint_hint.clone();
                        }
                    }
                    if let Some(ep) = linked_ep {
                        if self
                            .endpoint_pins
                            .contains_key(&(self.network_name.clone(), ep.clone()))
                        {
                            target_endpoints.insert(ep);
                            planned_changes += 1;
                            will_change_disk = true;
                        }
                    }
                }
                if let Some(ep) = ep_clean {
                    if self
                        .endpoint_pins
                        .contains_key(&(self.network_name.clone(), ep.to_string()))
                    {
                        if target_endpoints.insert(ep.to_string()) {
                            planned_changes += 1;
                        }
                        will_change_disk = true;
                    }
                    for entry in self.pinned_identity.iter() {
                        if entry.key().0 == self.network_name
                            && entry.value().endpoint_hint.as_deref() == Some(ep)
                            && target_pids.insert(entry.key().1)
                        {
                            planned_changes += 1;
                        }
                    }
                    for entry in self.endpoint_hints.iter() {
                        if entry.value().as_str() == ep {
                            target_pids.insert(*entry.key());
                        }
                    }
                    for entry in self.identity_alerts.iter() {
                        if entry.value().endpoint_hint == ep
                            && !target_pids.contains(entry.key())
                        {
                            planned_changes += 1;
                        }
                    }
                }
            }

            if planned_changes == 0 {
                // Verify disk trust store is still healthy/readable if present.
                if let Some(path) = self.trust_file.as_deref() {
                    let _io_guard = self.trust_io_lock.lock().unwrap();
                    match load_trust_file_checked(path) {
                        TrustLoadOutcome::Missing | TrustLoadOutcome::Loaded(_) => {}
                        TrustLoadOutcome::Corrupted(msg) => {
                            *self.trust_store_health.lock().unwrap() =
                                TrustStoreHealth::Corrupted(msg.clone());
                            return ResetE2eTrustResponse {
                                cleared: false,
                                cleared_count: 0,
                                ok: false,
                                status: "trust_store_corrupted".to_string(),
                                error: msg,
                                persisted: false,
                            };
                        }
                        TrustLoadOutcome::Unreadable(msg) => {
                            *self.trust_store_health.lock().unwrap() =
                                TrustStoreHealth::Unreadable(msg.clone());
                            return ResetE2eTrustResponse {
                                cleared: false,
                                cleared_count: 0,
                                ok: false,
                                status: "trust_store_unreadable".to_string(),
                                error: msg,
                                persisted: false,
                            };
                        }
                    }
                }
                return ResetE2eTrustResponse {
                    cleared: false,
                    cleared_count: 0,
                    ok: true,
                    status: "no_change".to_string(),
                    error: String::new(),
                    persisted: true,
                };
            }

            // Step 2: Prepare candidate disk snapshot & persist BEFORE mutating memory.
            if self.trust_file.is_some() && will_change_disk {
                let mut candidate_room_entries = BTreeMap::new();
                if !clear_room {
                    for entry in self.endpoint_pins.iter() {
                        if entry.key().0 == self.network_name
                            && !target_endpoints.contains(&entry.key().1)
                        {
                            candidate_room_entries
                                .insert(entry.key().1.clone(), encode_hex32(entry.value()));
                        }
                    }
                }
                if let Err(err) = self.persist_room_pins_snapshot(&candidate_room_entries) {
                    tracing::error!(
                        room = %self.network_name,
                        ?peer_id,
                        ?ep_clean,
                        clear_room,
                        status = err.status,
                        err = %err.message,
                        "aborting e2e trust reset because disk persistence failed; live trusted state preserved"
                    );
                    return ResetE2eTrustResponse {
                        cleared: false,
                        cleared_count: 0,
                        ok: false,
                        status: err.status.to_string(),
                        error: err.message,
                        persisted: false,
                    };
                }
            }

            // Step 3: Disk persistence succeeded (or no disk change needed); commit in-memory removals.
            let mut cleared = 0u32;
            if clear_room {
                cleared += self.sessions.len() as u32;
                self.sessions.clear();
                self.in_flight_offers.clear();
                self.last_offer_attempt.clear();
                cleared += self.identity_alerts.len() as u32;
                self.identity_alerts.clear();
                let before_pins = self.pinned_identity.len();
                self.pinned_identity
                    .retain(|(room, _), _| room != &self.network_name);
                cleared += before_pins.saturating_sub(self.pinned_identity.len()) as u32;
                let before_ep = self.endpoint_pins.len();
                self.endpoint_pins
                    .retain(|(room, _), _| room != &self.network_name);
                cleared += before_ep.saturating_sub(self.endpoint_pins.len()) as u32;
                tracing::warn!(room = %self.network_name, cleared, "e2e room trust store explicitly reset and persisted");
            } else {
                for pid in &target_pids {
                    self.in_flight_offers.remove(pid);
                    self.last_offer_attempt.remove(pid);
                    if self.sessions.remove(pid).is_some() {
                        cleared += 1;
                    }
                    if self.identity_alerts.remove(pid).is_some() {
                        cleared += 1;
                    }
                    if self
                        .pinned_identity
                        .remove(&(self.network_name.clone(), *pid))
                        .is_some()
                    {
                        cleared += 1;
                    }
                }
                for ep in &target_endpoints {
                    if self
                        .endpoint_pins
                        .remove(&(self.network_name.clone(), ep.clone()))
                        .is_some()
                    {
                        cleared += 1;
                    }
                }
                if let Some(ep) = ep_clean {
                    let before_alerts = self.identity_alerts.len();
                    self.identity_alerts.retain(|_, alert| alert.endpoint_hint != ep);
                    cleared += before_alerts.saturating_sub(self.identity_alerts.len()) as u32;
                }
                tracing::warn!(?peer_id, ?ep_clean, cleared, "e2e peer trust explicitly reset and persisted");
            }

            ResetE2eTrustResponse {
                cleared: cleared > 0,
                cleared_count: cleared,
                ok: true,
                status: if cleared > 0 { "ok" } else { "no_change" }.to_string(),
                error: String::new(),
                persisted: true,
            }
        }

        pub fn try_build_offer(
            &self,
            responder_peer_id: PeerId,
        ) -> Result<(StaticSecret, PublicKey, E2eHandshakeRequest), Error> {
            let id = self.require_healthy_identity()?;
            let secret = StaticSecret::random_from_rng(rand::thread_rng());
            let eph_pub = PublicKey::from(&secret);
            let attempt_id = next_attempt_id(&self.attempt_counter);
            let signature = id.sign(&offer_transcript(
                self.my_peer_id,
                eph_pub.as_bytes(),
                responder_peer_id,
                attempt_id,
            ));
            Ok((
                secret,
                eph_pub,
                E2eHandshakeRequest {
                    my_peer_id: self.my_peer_id,
                    ephemeral_pubkey: eph_pub.as_bytes().to_vec(),
                    identity_pubkey: id.public_key().to_vec(),
                    signature,
                    attempt_id,
                },
            ))
        }

        #[cfg(test)]
        pub fn build_offer(
            &self,
            responder_peer_id: PeerId,
        ) -> (StaticSecret, PublicKey, E2eHandshakeRequest) {
            self.try_build_offer(responder_peer_id)
                .expect("healthy local identity in test")
        }

        fn check_pin(&self, peer_id: PeerId, identity: &[u8; 32]) -> Result<(), Error> {
            let key = (self.network_name.clone(), peer_id);
            let endpoint_hint = self.endpoint_hints.get(&peer_id).map(|v| v.clone());
            if self.trust_file.is_some() {
                let health = self.trust_store_health.lock().unwrap().clone();
                if health.blocks_tofu_and_overwrite() {
                    let ep = endpoint_hint.clone().unwrap_or_default();
                    let observed_fp = fingerprint_pubkey(identity);
                    self.identity_alerts.insert(
                        peer_id,
                        E2eIdentityAlert {
                            peer_id,
                            endpoint_hint: ep.clone(),
                            expected_fingerprint: String::new(),
                            observed_fingerprint: observed_fp,
                            reason: health.alert_reason().to_string(),
                        },
                    );
                    tracing::error!(
                        ?peer_id,
                        endpoint = %ep,
                        reason = health.alert_reason(),
                        "e2e rejected handshake: persisted trust store is corrupted or unreadable"
                    );
                    return Err(Error::HandshakeRejected(
                        "e2e trust store corrupted or unreadable; refusing automatic TOFU",
                    ));
                }
            }
            if let Some(mut pinned) = self.pinned_identity.get_mut(&key) {
                if pinned.identity != *identity {
                    let expected_fp = fingerprint_pubkey(&pinned.identity);
                    let observed_fp = fingerprint_pubkey(identity);
                    let ep = endpoint_hint
                        .or_else(|| pinned.endpoint_hint.clone())
                        .unwrap_or_default();
                    drop(pinned);
                    self.identity_alerts.insert(
                        peer_id,
                        E2eIdentityAlert {
                            peer_id,
                            endpoint_hint: ep.clone(),
                            expected_fingerprint: expected_fp.clone(),
                            observed_fingerprint: observed_fp.clone(),
                            reason: "peer_id_identity_changed".to_string(),
                        },
                    );
                    tracing::warn!(
                        ?peer_id,
                        endpoint = %ep,
                        expected = %expected_fp,
                        observed = %observed_fp,
                        "e2e rejected handshake: identity key changed for pinned peer"
                    );
                    return Err(Error::HandshakeRejected(
                        "identity key changed for a pinned peer",
                    ));
                }
                pinned.disconnected = false;
                if pinned.endpoint_hint.is_none() {
                    pinned.endpoint_hint = endpoint_hint.clone();
                }
                drop(pinned);
            }

            if self.trust_file.is_some() {
                if let Some(ep) = endpoint_hint.as_ref() {
                    let ep_key = (self.network_name.clone(), ep.clone());
                    if let Some(expected) = self.endpoint_pins.get(&ep_key) {
                        if *expected != *identity {
                            let expected_fp = fingerprint_pubkey(expected.value());
                            let observed_fp = fingerprint_pubkey(identity);
                            drop(expected);
                            self.identity_alerts.insert(
                                peer_id,
                                E2eIdentityAlert {
                                    peer_id,
                                    endpoint_hint: ep.clone(),
                                    expected_fingerprint: expected_fp.clone(),
                                    observed_fingerprint: observed_fp.clone(),
                                    reason: "endpoint_identity_changed".to_string(),
                                },
                            );
                            tracing::warn!(
                                ?peer_id,
                                endpoint = %ep,
                                expected = %expected_fp,
                                observed = %observed_fp,
                                "e2e rejected handshake: identity key changed for trusted room endpoint"
                            );
                            return Err(Error::HandshakeRejected(
                                "identity key changed for a trusted room endpoint",
                            ));
                        }
                    } else {
                        let mut candidate_room_entries = self.snapshot_room_endpoint_pins();
                        candidate_room_entries.insert(ep.clone(), encode_hex32(identity));
                        if let Err(err) = self.persist_room_pins_snapshot(&candidate_room_entries) {
                            let observed_fp = fingerprint_pubkey(identity);
                            self.identity_alerts.insert(
                                peer_id,
                                E2eIdentityAlert {
                                    peer_id,
                                    endpoint_hint: ep.clone(),
                                    expected_fingerprint: String::new(),
                                    observed_fingerprint: observed_fp,
                                    reason: "trust_store_write_failed".to_string(),
                                },
                            );
                            tracing::error!(
                                ?peer_id,
                                endpoint = %ep,
                                status = err.status,
                                err = %err.message,
                                "e2e rejected handshake: failed to persist endpoint trust pin"
                            );
                            return Err(Error::HandshakeRejected(
                                "failed to persist e2e trust pin",
                            ));
                        }
                        self.endpoint_pins.insert(ep_key, *identity);
                    }
                }
            }

            self.pinned_identity
                .entry(key)
                .and_modify(|rec| {
                    rec.disconnected = false;
                    if rec.endpoint_hint.is_none() {
                        rec.endpoint_hint = endpoint_hint.clone();
                    }
                })
                .or_insert(PeerPinRecord {
                    identity: *identity,
                    disconnected: false,
                    endpoint_hint,
                });
            self.identity_alerts.remove(&peer_id);
            Ok(())
        }

        fn check_capacity(&self, peer_id: PeerId) -> Result<(), Error> {
            #[cfg(test)]
            let session_cap = self.effective_max_sessions();
            #[cfg(not(test))]
            let session_cap = MAX_SESSIONS;
            if self.sessions.len() >= session_cap && !self.sessions.contains_key(&peer_id) {
                return Err(Error::HandshakeRejected("session table full"));
            }
            if self.pinned_identity.len() >= MAX_PINNED_IDENTITIES
                && !self
                    .pinned_identity
                    .contains_key(&(self.network_name.clone(), peer_id))
            {
                return Err(Error::HandshakeRejected("identity table full"));
            }
            Ok(())
        }

        pub fn handle_offer(
            &self,
            request: &E2eHandshakeRequest,
            observed_from_peer_id: Option<PeerId>,
        ) -> Result<(E2eHandshakeResponse, Arc<E2eSession>), Error> {
            let local_id = self.require_healthy_identity()?;
            if request.my_peer_id == 0 || request.my_peer_id == self.my_peer_id {
                return Err(Error::HandshakeRejected("invalid initiator peer id"));
            }
            // the claimed peer id must match what the RPC transport observed:
            // a mismatch is either a routing bug or an offer whose body was
            // rewritten in transit — both are refused instead of pinned
            if let Some(observed) = observed_from_peer_id {
                if observed != request.my_peer_id {
                    return Err(Error::HandshakeRejected(
                        "claimed peer id does not match the transport source",
                    ));
                }
            }
            // memory bounds: forged offers for bogus peer ids each used to
            // leave a permanent session and pin; at capacity, new offers are
            // declined and the initiator retries on its next data packet
            let _state = self.handshake_state.lock().unwrap();
            self.check_capacity(request.my_peer_id)?;
            let initiator_peer_id = request.my_peer_id;
            let initiator_eph: [u8; 32] = request
                .ephemeral_pubkey
                .as_slice()
                .try_into()
                .map_err(|_| Error::HandshakeRejected("bad ephemeral pubkey length"))?;
            let initiator_identity: [u8; 32] = request
                .identity_pubkey
                .as_slice()
                .try_into()
                .map_err(|_| Error::HandshakeRejected("bad identity pubkey length"))?;
            if request.signature.len() != ED25519_SIGNATURE_LEN {
                return Err(Error::HandshakeRejected("bad signature length"));
            }
            // verify possession first: a failed offer must not leave a pin
            // behind for an identity that never proved it holds the key
            if !verify_signature(
                &initiator_identity,
                &offer_transcript(
                    initiator_peer_id,
                    &initiator_eph,
                    self.my_peer_id,
                    request.attempt_id,
                ),
                &request.signature,
            ) {
                return Err(Error::HandshakeRejected("offer signature invalid"));
            }
            // attempt arbitration: a signed re-offer with an attempt id older
            // than the last one accepted from this identity is a stale retry
            // (slow RPC racing a fresh handshake); accepting it would let the
            // two ends converge on different exchanges
            match self.last_offer_attempt.get(&initiator_peer_id) {
                Some(seen) if request.attempt_id <= *seen => {
                    return Err(Error::HandshakeRejected("stale offer attempt"));
                }
                _ => {}
            }
            self.check_pin(initiator_peer_id, &initiator_identity)?;

            let responder_secret = StaticSecret::random_from_rng(rand::thread_rng());
            let responder_eph = PublicKey::from(&responder_secret);
            let shared = responder_secret.diffie_hellman(&PublicKey::from(initiator_eph));
            if !shared.was_contributory() {
                return Err(Error::HandshakeRejected("non-contributory key exchange"));
            }
            let (to_initiator, to_responder) = derive_direction_keys(
                &shared.to_bytes(),
                &transcript_salt(
                    initiator_peer_id,
                    &initiator_eph,
                    self.my_peer_id,
                    responder_eph.as_bytes(),
                ),
            )?;
            let session = make_session(
                initiator_peer_id,
                initiator_peer_id,
                to_initiator,
                to_responder,
                self.my_peer_id,
            );
            let effective = self.try_insert(session.clone());
            self.last_offer_attempt
                .insert(initiator_peer_id, request.attempt_id);
            if !Arc::ptr_eq(&effective, &session) {
                return Err(Error::PreferredInitiator(self.my_peer_id));
            }

            let signature = local_id.sign(&accept_transcript(
                self.my_peer_id,
                responder_eph.as_bytes(),
                initiator_peer_id,
                &initiator_eph,
            ));
            Ok((
                E2eHandshakeResponse {
                    my_peer_id: self.my_peer_id,
                    ephemeral_pubkey: responder_eph.as_bytes().to_vec(),
                    identity_pubkey: local_id.public_key().to_vec(),
                    signature,
                },
                effective,
            ))
        }

        pub fn accept_response(
            &self,
            responder_peer_id: PeerId,
            offer_secret: &StaticSecret,
            offer_eph: &PublicKey,
            response: &E2eHandshakeResponse,
            expected_attempt: Option<u64>,
        ) -> Result<Arc<E2eSession>, Error> {
            self.require_healthy_identity()?;
            let _state = self.handshake_state.lock().unwrap();
            if let Some(attempt) = expected_attempt {
                if !self
                    .in_flight_offers
                    .get(&responder_peer_id)
                    .is_some_and(|active| *active == attempt)
                {
                    return Err(Error::HandshakeRejected("retired offer attempt"));
                }
            }
            if response.my_peer_id != responder_peer_id {
                return Err(Error::HandshakeRejected("response from unexpected peer"));
            }
            let responder_eph: [u8; 32] = response
                .ephemeral_pubkey
                .as_slice()
                .try_into()
                .map_err(|_| Error::HandshakeRejected("bad ephemeral pubkey length"))?;
            let responder_identity: [u8; 32] = response
                .identity_pubkey
                .as_slice()
                .try_into()
                .map_err(|_| Error::HandshakeRejected("bad identity pubkey length"))?;
            if response.signature.len() != ED25519_SIGNATURE_LEN {
                return Err(Error::HandshakeRejected("bad signature length"));
            }
            if !verify_signature(
                &responder_identity,
                &accept_transcript(
                    responder_peer_id,
                    &responder_eph,
                    self.my_peer_id,
                    offer_eph.as_bytes(),
                ),
                &response.signature,
            ) {
                return Err(Error::HandshakeRejected("accept signature invalid"));
            }
            self.check_capacity(responder_peer_id)?;
            self.check_pin(responder_peer_id, &responder_identity)?;

            let shared = offer_secret.diffie_hellman(&PublicKey::from(responder_eph));
            if !shared.was_contributory() {
                return Err(Error::HandshakeRejected("non-contributory key exchange"));
            }
            let (to_initiator, to_responder) = derive_direction_keys(
                &shared.to_bytes(),
                &transcript_salt(
                    self.my_peer_id,
                    offer_eph.as_bytes(),
                    responder_peer_id,
                    &responder_eph,
                ),
            )?;
            let session = make_session(
                responder_peer_id,
                self.my_peer_id,
                to_initiator,
                to_responder,
                self.my_peer_id,
            );
            Ok(self.try_insert(session))
        }

        fn try_insert(&self, session: Arc<E2eSession>) -> Arc<E2eSession> {
            match self.sessions.entry(session.remote_peer_id) {
                Entry::Vacant(v) => {
                    v.insert(session.clone());
                    tracing::info!(peer = ?session.remote_peer_id, initiator = ?session.initiator_peer_id, "e2e session established");
                    session
                }
                Entry::Occupied(mut o) => {
                    // same initiator replacing its own session is the rekey /
                    // retry path and is always safe (both ends re-run the same
                    // exchange direction); a different initiator only wins by
                    // the lower-id rule. attempt arbitration upstream already
                    // rejected stale offers, so a replacement here is a fresh,
                    // signed, higher-attempt exchange
                    if o.get().initiator_peer_id >= session.initiator_peer_id
                        || o.get().established_at.elapsed() >= self.rekey_after
                    {
                        o.insert(session.clone());
                        tracing::info!(peer = ?session.remote_peer_id, initiator = ?session.initiator_peer_id, "e2e session replaced");
                        session
                    } else {
                        o.get().clone()
                    }
                }
            }
        }

        pub fn seal_if_established(&self, msg: &mut ZCPacket, dst_peer_id: PeerId) -> bool {
            if self.identity.is_err() {
                return false;
            }
            match self.sessions.get(&dst_peer_id) {
                Some(session) => {
                    if session.established_at.elapsed() >= self.rekey_after {
                        // age-triggered rekey: refuse to seal and fall through
                        // to the handshake path; the fresh session replaces the
                        // old one through the usual arbitration and the peer's
                        // new envelopes open under its own keys meanwhile
                        return false;
                    }
                    match session.seal(msg) {
                        Ok(()) => true,
                        Err(e) => {
                            tracing::warn!(?e, ?dst_peer_id, "e2e seal failed");
                            false
                        }
                    }
                }
                None => false,
            }
        }

        pub fn try_unseal(&self, msg: &mut ZCPacket, from_peer_id: PeerId) -> Result<(), Error> {
            let packet_type = msg.peer_manager_header().map(|hdr| hdr.packet_type);
            let is_data = matches!(packet_type,
                Some(t) if t == PacketType::Data as u8
                    || t == PacketType::KcpSrc as u8
                    || t == PacketType::KcpDst as u8);
            if !is_data || from_peer_id == self.my_peer_id {
                return Ok(());
            }
            self.require_healthy_identity()?;
            if msg.payload().first_chunk::<2>() != Some(&[ENVELOPE_MAGIC, ENVELOPE_VERSION]) {
                return Err(Error::EncryptionRequired(from_peer_id));
            }
            let session = self
                .sessions
                .get(&from_peer_id)
                .map(|entry| entry.clone())
                .ok_or(Error::SessionNotFound(from_peer_id))?;
            let ret = session.unseal(msg);
            if matches!(ret, Err(Error::SessionStale(_)))
                && self
                    .sessions
                    .remove_if(&from_peer_id, |_, current| Arc::ptr_eq(current, &session))
                    .is_some()
            {
                tracing::warn!(peer = ?from_peer_id,
                    "e2e session discarded after repeated decryption failures");
            }
            ret
        }

        pub fn on_peer_disconnected(&self, peer_id: PeerId) {
            let _state = self.handshake_state.lock().unwrap();
            self.in_flight_offers.remove(&peer_id);
            if self.sessions.remove(&peer_id).is_some() {
                tracing::debug!(?peer_id, "e2e ephemeral session dropped after peer disconnect");
            }
            // Keep the trusted identity pin across ordinary disconnects: an
            // outage must not let an attacker silently rebind the same PeerId
            // to a strange Ed25519 key. Only explicit trust reset or room exit
            // removes the pin.
            if let Some(mut pin) = self
                .pinned_identity
                .get_mut(&(self.network_name.clone(), peer_id))
            {
                pin.disconnected = true;
            }
            // Clear the offer attempt watermark so a returning peer whose
            // process restarted (with the same identity key) can re-handshake.
            self.last_offer_attempt.remove(&peer_id);
        }
    }

    pub struct E2eSessionManager {
        core: E2eCore,
        peer_rpc_mgr: Weak<PeerRpcManager>,
        global_ctx: ArcGlobalCtx,
        handshake_last_attempt: DashMap<PeerId, Instant>,
    }

    impl E2eSessionManager {
        pub fn new(
            my_peer_id: PeerId,
            peer_rpc_mgr: Weak<PeerRpcManager>,
            global_ctx: ArcGlobalCtx,
        ) -> Self {
            Self {
                core: E2eCore::new(my_peer_id, global_ctx.get_network_name()),
                peer_rpc_mgr,
                global_ctx,
                handshake_last_attempt: DashMap::new(),
            }
        }

        pub fn register_rpc_service(self: &Arc<Self>) {
            let Some(rpc_mgr) = self.peer_rpc_mgr.upgrade() else {
                tracing::warn!("e2e rpc service not registered: peer rpc manager is gone");
                return;
            };
            rpc_mgr.rpc_server().registry().register(
                E2eSessionRpcServer::new(self.clone()),
                &self.global_ctx.get_network_name(),
            );
        }

        pub fn seal_if_established(
            self: &Arc<Self>,
            msg: &mut ZCPacket,
            dst_peer_id: PeerId,
        ) -> bool {
            if dst_peer_id == self.core.my_peer_id {
                // self-addressed packets loop back inside this process and must
                // never enter the handshake path: the loopback reply of the
                // smoltcp stack resolves to our own peer id, and initiating an
                // offer to ourselves wedges the pipeline (rejected offer, then
                // an rpc round trip through the loopback conn)
                return false;
            }
            if self.core.seal_if_established(msg, dst_peer_id) {
                return true;
            }
            self.maybe_spawn_handshake(dst_peer_id);
            false
        }

        pub fn try_unseal(&self, msg: &mut ZCPacket, from_peer_id: PeerId) -> Result<(), Error> {
            self.core.try_unseal(msg, from_peer_id)
        }

        pub fn on_peer_disconnected(&self, peer_id: PeerId) {
            self.core.on_peer_disconnected(peer_id);
            self.handshake_last_attempt.remove(&peer_id);
        }

        pub fn retain_live_peers(&self, live: &std::collections::HashSet<PeerId>) {
            let _state = self.core.handshake_state.lock().unwrap();
            self.core.sessions.retain(|peer, _| live.contains(peer));
            for mut entry in self.core.pinned_identity.iter_mut() {
                if !live.contains(&entry.key().1) {
                    entry.value_mut().disconnected = true;
                }
            }
            self.core
                .last_offer_attempt
                .retain(|peer, _| live.contains(peer));
            self.core
                .in_flight_offers
                .retain(|peer, _| live.contains(peer));
            self.handshake_last_attempt
                .retain(|peer, _| live.contains(peer));
        }

        pub fn local_identity_fingerprint(&self) -> String {
            self.core.local_identity_fingerprint()
        }

        pub fn sign_relay_attestation(&self, authorized: bool, epoch: u64) -> RelayAuthAttestation {
            self.core.sign_relay_attestation(authorized, epoch)
        }

        pub fn record_peer_endpoint(&self, peer_id: PeerId, endpoint_hint: String) {
            self.core.record_peer_endpoint(peer_id, endpoint_hint);
        }

        pub fn verify_pinned_identity_if_known(&self, peer_id: PeerId, identity: &[u8; 32]) -> bool {
            self.core.verify_pinned_identity_if_known(peer_id, identity)
        }

        pub fn get_e2e_status(&self) -> GetE2eStatusResponse {
            self.core.get_e2e_status()
        }

        pub fn reset_trust(
            &self,
            peer_id: Option<PeerId>,
            endpoint_hint: Option<&str>,
            clear_room: bool,
        ) -> ResetE2eTrustResponse {
            let resp = self.core.reset_trust(peer_id, endpoint_hint, clear_room);
            if resp.ok && resp.cleared {
                if clear_room || endpoint_hint.is_some() {
                    self.handshake_last_attempt.clear();
                } else if let Some(pid) = peer_id {
                    self.handshake_last_attempt.remove(&pid);
                }
            }
            resp
        }

        fn maybe_spawn_handshake(self: &Arc<Self>, dst_peer_id: PeerId) {
            let now = Instant::now();
            if let Some(last) = self.handshake_last_attempt.get(&dst_peer_id) {
                if now.duration_since(*last) < HANDSHAKE_RETRY_INTERVAL {
                    return;
                }
            }
            self.handshake_last_attempt.insert(dst_peer_id, now);
            let mgr = self.clone();
            tokio::spawn(async move {
                mgr.initiate(dst_peer_id).await;
            });
        }

        async fn initiate(self: Arc<Self>, dst_peer_id: PeerId) {
            if dst_peer_id == self.core.my_peer_id {
                tracing::debug!("e2e handshake to self suppressed");
                return;
            }
            let Some(rpc_mgr) = self.peer_rpc_mgr.upgrade() else {
                return;
            };
            // one in-flight initiator exchange per destination: with the RPC
            // timeout longer than the retry interval, a second spawned attempt
            // could otherwise race the first toward the same responder and the
            // two ends could converge on different exchanges (diverged keys,
            // silent drops until the age rekey)
            let (offer_secret, offer_eph, request) = match self.core.try_build_offer(dst_peer_id) {
                Ok(offer) => offer,
                Err(e) => {
                    tracing::error!(?e, peer = ?dst_peer_id, "e2e handshake aborted: local identity unavailable");
                    return;
                }
            };
            let attempt_id = request.attempt_id;
            match self.core.in_flight_offers.entry(dst_peer_id) {
                Entry::Vacant(v) => {
                    v.insert(attempt_id);
                }
                Entry::Occupied(_) => {
                    tracing::debug!(peer = ?dst_peer_id, "e2e handshake already in flight");
                    return;
                }
            }
            // Keep an attempt marker, never a shard lock, across the RPC await.
            crate::defer! {
                self.core.in_flight_offers.remove_if(&dst_peer_id, |_, active| *active == attempt_id);
            }
            let stub = rpc_mgr
                .rpc_client()
                .scoped_client::<E2eSessionRpcClientFactory<BaseController>>(
                    self.core.my_peer_id,
                    dst_peer_id,
                    self.global_ctx.get_network_name(),
                );
            let mut ctrl = BaseController::default();
            ctrl.set_timeout_ms(3000);
            match stub.handshake(ctrl, request).await {
                Ok(response) => {
                    if let Err(e) = self.core.accept_response(
                        dst_peer_id,
                        &offer_secret,
                        &offer_eph,
                        &response,
                        Some(attempt_id),
                    ) {
                        tracing::warn!(?e, peer = ?dst_peer_id, "e2e handshake response rejected");
                    }
                }
                Err(e) => tracing::debug!(?e, peer = ?dst_peer_id, "e2e handshake rpc failed"),
            }
        }
    }

    #[async_trait::async_trait]
    impl E2eSessionRpc for Arc<E2eSessionManager> {
        type Controller = BaseController;

        async fn handshake(
            &self,
            ctrl: BaseController,
            request: E2eHandshakeRequest,
        ) -> Result<E2eHandshakeResponse, rpc_types::error::Error> {
            // inbound offer rate cap: the retry interval limits each pair, the
            // semaphore bounds total concurrent crypto work when many peers
            // (or a hostile one) offer at once; a declined offer is retried by
            // the peer's next data packet, so no queue is needed
            let Ok(_permit) = self.core.handshake_permits.try_acquire() else {
                tracing::debug!(from = ?request.my_peer_id, "e2e handshake declined: too many concurrent offers");
                return Err(rpc_types::error::Error::ExecutionError(anyhow::anyhow!(
                    "e2e handshake busy"
                )));
            };
            // observed_from_peer_id comes from the RPC packet header written
            // by the transport, not from the request body: an offer whose
            // claimed id disagrees with where it actually came from is
            // refused before any crypto or pin work happens
            let observed = ctrl.observed_from_peer_id;
            self.core
                .handle_offer(&request, observed)
                .map(|(resp, _)| resp)
                .map_err(|e| {
                    if matches!(e, Error::PreferredInitiator(_)) {
                        self.handshake_last_attempt.remove(&request.my_peer_id);
                        self.maybe_spawn_handshake(request.my_peer_id);
                    }
                    tracing::debug!(?e, from = ?request.my_peer_id, "e2e handshake offer rejected");
                    rpc_types::error::Error::ExecutionError(anyhow::anyhow!(
                        "e2e handshake rejected"
                    ))
                })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::tunnel::packet_def::PacketType;

        fn make_core(peer_id: PeerId) -> E2eCore {
            E2eCore::new(peer_id, "test-room".to_string())
        }

        fn packet(payload: &[u8]) -> ZCPacket {
            let mut p = ZCPacket::new_with_payload(payload);
            p.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
            p
        }

        // a (smaller id) initiates toward b, as the ordering rule prefers
        fn establish(a: &E2eCore, b: &E2eCore) {
            let (secret, eph, offer) = a.build_offer(b.my_peer_id);
            let (resp, _) = b.handle_offer(&offer, None).unwrap();
            a.accept_response(b.my_peer_id, &secret, &eph, &resp, None)
                .unwrap();
        }

        #[tokio::test]
        async fn pending_handshake_releases_the_map_lock() {
            use crate::peers::tests::create_mock_peer_manager;

            let peer = create_mock_peer_manager().await;
            let manager = Arc::new(E2eSessionManager::new(
                peer.my_peer_id(),
                Arc::downgrade(&peer.get_peer_rpc_mgr()),
                peer.get_global_ctx(),
            ));
            let remote = peer.my_peer_id().wrapping_add(1);
            let mut exchange = Box::pin(manager.clone().initiate(remote));
            assert!(futures::poll!(exchange.as_mut()).is_pending());
            assert!(
                matches!(
                    manager.core.in_flight_offers.try_get(&remote),
                    dashmap::try_result::TryResult::Present(_)
                ),
                "a pending RPC must not keep the DashMap shard locked"
            );
            drop(exchange);
            assert!(!manager.core.in_flight_offers.contains_key(&remote));
        }

        #[tokio::test]
        async fn cancelled_exchange_cannot_remove_a_replacement_attempt() {
            use crate::peers::tests::create_mock_peer_manager;

            let peer = create_mock_peer_manager().await;
            let manager = Arc::new(E2eSessionManager::new(
                peer.my_peer_id(),
                Arc::downgrade(&peer.get_peer_rpc_mgr()),
                peer.get_global_ctx(),
            ));
            let remote = peer.my_peer_id().wrapping_add(1);
            let mut old = Box::pin(manager.clone().initiate(remote));
            assert!(futures::poll!(old.as_mut()).is_pending());
            let old_attempt = *manager.core.in_flight_offers.get(&remote).unwrap();
            let mut duplicate = Box::pin(manager.clone().initiate(remote));
            assert!(futures::poll!(duplicate.as_mut()).is_ready());
            assert_eq!(
                *manager.core.in_flight_offers.get(&remote).unwrap(),
                old_attempt
            );

            manager.on_peer_disconnected(remote);
            let mut replacement = Box::pin(manager.clone().initiate(remote));
            assert!(futures::poll!(replacement.as_mut()).is_pending());
            let new_attempt = *manager.core.in_flight_offers.get(&remote).unwrap();
            assert!(new_attempt > old_attempt);
            drop(old);
            assert_eq!(
                *manager.core.in_flight_offers.get(&remote).unwrap(),
                new_attempt
            );
            drop(replacement);
            assert!(!manager.core.in_flight_offers.contains_key(&remote));
        }

        #[tokio::test]
        async fn simultaneous_rpc_handshakes_finish_on_a_single_thread() {
            use crate::peers::tests::{
                connect_peer_manager, create_mock_peer_manager, wait_route_appear,
            };

            let peer_a = create_mock_peer_manager().await;
            let peer_b = create_mock_peer_manager().await;
            connect_peer_manager(peer_a.clone(), peer_b.clone()).await;
            wait_route_appear(peer_a.clone(), peer_b.clone())
                .await
                .unwrap();
            let a = Arc::new(E2eSessionManager::new(
                peer_a.my_peer_id(),
                Arc::downgrade(&peer_a.get_peer_rpc_mgr()),
                peer_a.get_global_ctx(),
            ));
            let b = Arc::new(E2eSessionManager::new(
                peer_b.my_peer_id(),
                Arc::downgrade(&peer_b.get_peer_rpc_mgr()),
                peer_b.get_global_ctx(),
            ));
            a.register_rpc_service();
            b.register_rpc_service();
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    a.clone().initiate(peer_b.my_peer_id()),
                    b.clone().initiate(peer_a.my_peer_id())
                );
            })
            .await
            .unwrap();
            assert!(a.core.in_flight_offers.is_empty());
            assert!(b.core.in_flight_offers.is_empty());
            for _ in 0..3 {
                let mut msg = packet(b"after rpc completion");
                assert!(a.seal_if_established(&mut msg, peer_b.my_peer_id()));
                assert!(b.try_unseal(&mut msg, peer_a.my_peer_id()).is_ok());
                assert_eq!(msg.payload(), b"after rpc completion");
                let mut reply = packet(b"return path");
                assert!(b.seal_if_established(&mut reply, peer_a.my_peer_id()));
                assert!(a.try_unseal(&mut reply, peer_b.my_peer_id()).is_ok());
                assert_eq!(reply.payload(), b"return path");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let (lower, higher) = if a.core.my_peer_id < b.core.my_peer_id {
                (&a, &b)
            } else {
                (&b, &a)
            };
            higher.core.sessions.remove(&lower.core.my_peer_id);
            tokio::time::timeout(Duration::from_secs(5), async {
                higher.clone().initiate(lower.core.my_peer_id).await;
                while !higher.core.sessions.contains_key(&lower.core.my_peer_id)
                    || !lower.core.in_flight_offers.is_empty()
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            let mut repaired = packet(b"unilateral loss repaired");
            assert!(higher.seal_if_established(&mut repaired, lower.core.my_peer_id));
            assert!(lower
                .try_unseal(&mut repaired, higher.core.my_peer_id)
                .is_ok());
            assert_eq!(repaired.payload(), b"unilateral loss repaired");
        }

        #[test]
        fn old_envelope_during_a_race_does_not_block_the_winning_exchange() {
            let a = make_core(1);
            let b = make_core(2);
            let (secret_a, eph_a, offer_a) = a.build_offer(2);
            let (secret_b, eph_b, offer_b) = b.build_offer(1);
            let (response_b, _) = a.handle_offer(&offer_b, Some(2)).unwrap();
            let mut old = packet(b"in flight under the losing key");
            assert!(a.seal_if_established(&mut old, 2));
            let (response_a, _) = b.handle_offer(&offer_a, Some(1)).unwrap();
            assert!(matches!(
                b.try_unseal(&mut old, 1),
                Err(Error::DecryptionFailed)
            ));
            a.accept_response(2, &secret_a, &eph_a, &response_a, None)
                .unwrap();
            b.accept_response(1, &secret_b, &eph_b, &response_b, None)
                .unwrap();
            for (sender, receiver) in [(&a, &b), (&b, &a)] {
                let mut msg = packet(b"winning exchange");
                assert!(sender.seal_if_established(&mut msg, receiver.my_peer_id));
                assert!(receiver.try_unseal(&mut msg, sender.my_peer_id).is_ok());
                assert_eq!(msg.payload(), b"winning exchange");
            }
        }

        #[test]
        fn an_aged_session_can_be_rekeyed_by_the_larger_peer() {
            let mut a = make_core(1);
            let mut b = make_core(2);
            establish(&a, &b);
            a.rekey_after = Duration::ZERO;
            b.rekey_after = Duration::ZERO;
            let (secret, eph, offer) = b.build_offer(1);
            let (response, _) = a.handle_offer(&offer, Some(2)).unwrap();
            b.accept_response(1, &secret, &eph, &response, None)
                .unwrap();
            a.rekey_after = Duration::from_secs(REKEY_AFTER_SECS);
            b.rekey_after = Duration::from_secs(REKEY_AFTER_SECS);
            let mut msg = packet(b"larger peer rekey");
            assert!(b.seal_if_established(&mut msg, 1));
            assert!(a.try_unseal(&mut msg, 2).is_ok());
            assert_eq!(msg.payload(), b"larger peer rekey");
        }

        #[test]
        fn rejected_offer_does_not_acknowledge_an_uninstalled_session() {
            let a = make_core(1);
            let b = make_core(2);
            establish(&a, &b);
            let (_, _, offer) = b.build_offer(1);
            assert!(matches!(
                a.handle_offer(&offer, Some(2)),
                Err(Error::PreferredInitiator(1))
            ));
            let mut msg = packet(b"original session");
            assert!(b.seal_if_established(&mut msg, 1));
            assert!(a.try_unseal(&mut msg, 2).is_ok());
        }

        #[test]
        fn unsealed_data_and_header_tampering_are_rejected() {
            let a = make_core(1);
            let b = make_core(2);
            establish(&a, &b);
            assert!(matches!(
                b.try_unseal(&mut packet(b"unsealed"), 1),
                Err(Error::EncryptionRequired(1))
            ));
            let mut msg = packet(b"sealed data");
            assert!(a.seal_if_established(&mut msg, 2));
            msg.mut_peer_manager_header().unwrap().packet_type = PacketType::KcpSrc as u8;
            assert!(matches!(
                b.try_unseal(&mut msg, 1),
                Err(Error::DecryptionFailed)
            ));
            let mut control = packet(b"control rpc");
            control.mut_peer_manager_header().unwrap().packet_type = PacketType::RpcReq as u8;
            assert!(b.try_unseal(&mut control, 1).is_ok());
        }

        #[tokio::test]
        async fn reconciliation_retains_live_sessions_and_marks_departed_pins_disconnected() {
            use crate::common::global_ctx::tests::get_mock_global_ctx;
            let manager = E2eSessionManager::new(1, Weak::new(), get_mock_global_ctx());
            let b = E2eCore::new(2, manager.core.network_name.clone());
            let c = E2eCore::new(3, manager.core.network_name.clone());
            establish(&manager.core, &b);
            establish(&manager.core, &c);
            manager.handshake_last_attempt.insert(3, Instant::now());
            manager.core.in_flight_offers.insert(3, 1);
            manager.retain_live_peers(&[2].into_iter().collect());
            assert!(manager.core.sessions.contains_key(&2));
            assert!(!manager.core.sessions.contains_key(&3));
            let departed_pin = manager
                .core
                .pinned_identity
                .get(&(manager.core.network_name.clone(), 3))
                .expect("identity pin must survive disconnect/reconciliation");
            assert!(departed_pin.disconnected);
            drop(departed_pin);
            assert!(!manager.core.in_flight_offers.contains_key(&3));
            assert!(!manager.handshake_last_attempt.contains_key(&3));
            let mut packet = packet(b"live peer");
            assert!(manager.core.seal_if_established(&mut packet, 2));
            assert!(b.try_unseal(&mut packet, 1).is_ok());
        }

        #[test]
        fn replay_window_accepts_new_and_rejects_duplicates() {
            let mut w = ReplayWindow::default();
            assert!(w.check_and_insert(1));
            assert!(!w.check_and_insert(1));
            assert!(w.check_and_insert(5));
            assert!(w.check_and_insert(3));
            assert!(!w.check_and_insert(3));
            assert!(w.check_and_insert(100));
            // 64 slots below the highest seq are remembered, older is not
            assert!(!w.check_and_insert(36));
            assert!(w.check_and_insert(37));
        }

        #[test]
        fn sealed_packets_roundtrip_in_both_directions() {
            let a = make_core(1);
            let b = make_core(2);
            establish(&a, &b);

            let mut msg = packet(b"hello game");
            assert!(a.seal_if_established(&mut msg, 2));
            assert_eq!(msg.payload().len(), 10 + ENVELOPE_PREFIX_LEN + TAIL_LEN);
            assert!(b.try_unseal(&mut msg, 1).is_ok());
            assert_eq!(msg.payload(), b"hello game");

            let mut reply = packet(b"hello back");
            assert!(b.seal_if_established(&mut reply, 1));
            assert!(a.try_unseal(&mut reply, 2).is_ok());
            assert_eq!(reply.payload(), b"hello back");
        }

        #[test]
        fn self_addressed_sends_never_enter_the_handshake_path() {
            // the smoltcp loopback reply resolves to our own peer id; sealing
            // toward self must refuse without spawning an offer to ourselves
            let a = make_core(7);
            let mut msg = packet(b"loopback syn-ack");
            assert!(!a.seal_if_established(&mut msg, 7));
            // untouched payload: caller falls through to the room cipher
            assert_eq!(msg.payload(), b"loopback syn-ack");
            // no session or pin was created for our own id
            assert!(a.sessions.get(&7).is_none());
            assert!(a
                .pinned_identity
                .get(&("test-room".to_string(), 7))
                .is_none());
        }

        #[test]
        fn tampered_envelopes_fail_to_open() {
            let a = make_core(1);
            let b = make_core(2);
            establish(&a, &b);

            let mut msg = packet(b"payload");
            assert!(a.seal_if_established(&mut msg, 2));
            let mut rebuilt = msg.clone();
            rebuilt.mut_payload()[4] ^= 0x01;
            assert!(matches!(
                b.try_unseal(&mut rebuilt, 1),
                Err(Error::DecryptionFailed)
            ));
        }

        #[test]
        fn replayed_envelopes_are_dropped() {
            let a = make_core(1);
            let b = make_core(2);
            establish(&a, &b);

            let mut msg = packet(b"once");
            assert!(a.seal_if_established(&mut msg, 2));
            let mut first = msg.clone();
            assert!(b.try_unseal(&mut first, 1).is_ok());

            let mut second = msg;
            assert!(matches!(
                b.try_unseal(&mut second, 1),
                Err(Error::Replay(_))
            ));
        }

        #[test]
        fn envelopes_without_a_session_and_unsealed_data_are_rejected() {
            let a = make_core(1);
            let b = make_core(2);
            // no handshake between a and b
            let mut crafted_payload = vec![ENVELOPE_MAGIC, ENVELOPE_VERSION];
            crafted_payload.extend_from_slice(&[0u8; 30]);
            let mut crafted = packet(&crafted_payload);
            assert!(matches!(
                b.try_unseal(&mut crafted, 1),
                Err(Error::SessionNotFound(1))
            ));
            let mut plain = packet(b"plain");
            assert!(matches!(
                b.try_unseal(&mut plain, 1),
                Err(Error::EncryptionRequired(1))
            ));
            assert_eq!(plain.payload(), b"plain");
            assert!(!a.seal_if_established(&mut plain, 2));
        }

        #[test]
        fn plaintext_colliding_with_the_prefix_is_dropped_when_a_session_exists() {
            let a = make_core(1);
            let b = make_core(2);
            establish(&a, &b);
            // documented tradeoff: a payload that happens to start with the
            // magic bytes is treated as an envelope and fails to open
            let mut colliding_payload = vec![ENVELOPE_MAGIC, ENVELOPE_VERSION];
            colliding_payload.extend_from_slice(&[7u8; 40]);
            let mut colliding = packet(&colliding_payload);
            assert!(b.try_unseal(&mut colliding, 1).is_err());
        }

        #[test]
        fn full_exchange_survives_a_both_sides_race() {
            let a = make_core(1);
            let b = make_core(2);
            // both sides initiate at once
            let (secret_a, eph_a, offer_a) = a.build_offer(2);
            let (secret_b, eph_b, offer_b) = b.build_offer(1);
            // each offer is handled before the responses come back
            let (resp_to_a, _) = b.handle_offer(&offer_a, None).unwrap();
            let (resp_to_b, _) = a.handle_offer(&offer_b, None).unwrap();
            a.accept_response(2, &secret_a, &eph_a, &resp_to_a, None)
                .unwrap();
            b.accept_response(1, &secret_b, &eph_b, &resp_to_b, None)
                .unwrap();

            // the session initiated by the smaller peer id must win on both
            // sides, otherwise sealed traffic would not open
            let mut msg = packet(b"race");
            assert!(a.seal_if_established(&mut msg, 2));
            assert!(b.try_unseal(&mut msg, 1).is_ok());
            assert_eq!(msg.payload(), b"race");
            let mut reply = packet(b"ecar");
            assert!(b.seal_if_established(&mut reply, 1));
            assert!(a.try_unseal(&mut reply, 2).is_ok());
            assert_eq!(reply.payload(), b"ecar");
        }

        #[test]
        fn larger_initiator_session_is_kept_when_no_smaller_one_exists() {
            // one-way traffic from the larger peer must still get a session:
            // the preference rule only overrides when both sessions exist
            let a = make_core(1);
            let b = make_core(5);
            let (secret, eph, offer) = b.build_offer(1);
            let (resp, session_on_a) = a.handle_offer(&offer, None).unwrap();
            let session_on_b = b.accept_response(1, &secret, &eph, &resp, None).unwrap();
            assert_eq!(session_on_a.initiator_peer_id, 5);
            assert_eq!(session_on_b.initiator_peer_id, 5);

            let mut msg = packet(b"downstream");
            assert!(b.seal_if_established(&mut msg, 1));
            assert!(a.try_unseal(&mut msg, 5).is_ok());
            assert_eq!(msg.payload(), b"downstream");
        }

        #[test]
        fn pinned_identity_change_is_rejected() {
            let a = make_core(1);
            let b = make_core(2);
            establish(&a, &b);
            // a "new" node claiming the same peer id but holding a different
            // identity key must not get a session
            let impostor = make_core(1);
            let (_, _, offer) = impostor.build_offer(2);
            assert!(b.handle_offer(&offer, None).is_err());
        }

        #[test]
        fn persisted_identity_survives_a_restart() {
            let dir = std::env::temp_dir().join(format!("e2e-id-test-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("identity.key");
            let first = NodeIdentity::load_or_create_checked(Some(&path)).unwrap();
            // the key document must be on disk after the first run
            let stored = std::fs::read(&path).expect("identity file written");
            let second = NodeIdentity::load_or_create_checked(Some(&path)).unwrap();
            assert_eq!(
                first.public, second.public,
                "restart with a persisted key must keep the same identity"
            );
            // loading must come from the file, not from a fresh generation
            assert_eq!(
                second.public.as_slice(),
                Ed25519KeyPair::from_pkcs8(stored.as_ref())
                    .expect("stored pkcs8 parses")
                    .public_key()
                    .as_ref()
            );
            // a fresh nameless identity is still per-process random
            assert_ne!(
                first.public,
                NodeIdentity::new_random().public,
                "identity without a path must not be predictable"
            );
            std::fs::remove_dir_all(&dir).ok();
        }

        #[test]
        fn malformed_offers_are_rejected() {
            let b = make_core(2);
            let (_, _, mut offer) = make_core(1).build_offer(2);
            offer.signature.truncate(32);
            assert!(b.handle_offer(&offer, None).is_err());
            let (_, _, mut offer) = make_core(1).build_offer(2);
            offer.ephemeral_pubkey.truncate(16);
            assert!(b.handle_offer(&offer, None).is_err());
        }

        #[test]
        fn disconnected_peer_drops_session_but_keeps_identity_pin() {
            let a = make_core(1);
            let b = make_core(2);
            establish(&a, &b);
            assert!(a.seal_if_established(&mut packet(b"x"), 2));
            b.on_peer_disconnected(1);
            // ephemeral session is dropped immediately on disconnect
            let mut msg = packet(b"stale");
            assert!(a.seal_if_established(&mut msg, 2));
            assert!(b.try_unseal(&mut msg, 1).is_err());

            // an impostor reusing PeerId 1 with a different key is rejected
            // and generates an identity-change alert
            let impostor = make_core(1);
            let (_, _, forged_offer) = impostor.build_offer(2);
            assert!(b.handle_offer(&forged_offer, Some(1)).is_err());
            let status = b.get_e2e_status();
            assert_eq!(status.alerts.len(), 1);
            assert_eq!(status.alerts[0].peer_id, 1);
            assert_eq!(status.alerts[0].reason, "peer_id_identity_changed");

            // the genuine peer (same Ed25519 identity) reconnects cleanly
            let (secret, eph, offer) = a.build_offer(2);
            let (resp, _) = b.handle_offer(&offer, Some(1)).unwrap();
            a.accept_response(2, &secret, &eph, &resp, None).unwrap();
            assert!(b.get_e2e_status().alerts.is_empty());
            let mut msg2 = packet(b"reconnected");
            assert!(a.seal_if_established(&mut msg2, 2));
            assert!(b.try_unseal(&mut msg2, 1).is_ok());
            assert_eq!(msg2.payload(), b"reconnected");

            // explicit user trust reset allows a replacement identity after key loss
            b.on_peer_disconnected(1);
            let reset = b.reset_trust(Some(1), None, false);
            assert!(reset.ok && reset.cleared && reset.cleared_count > 0 && reset.persisted);
            let replacement = make_core(1);
            let (rep_secret, rep_eph, rep_offer) = replacement.build_offer(2);
            let (rep_resp, _) = b.handle_offer(&rep_offer, Some(1)).unwrap();
            replacement
                .accept_response(2, &rep_secret, &rep_eph, &rep_resp, None)
                .unwrap();
        }

        #[test]
        fn persisted_room_endpoint_trust_survives_peer_id_change_and_flags_key_change() {
            let dir = std::env::temp_dir().join(format!(
                "e2e-trust-test-{}-{}",
                std::process::id(),
                rand::random::<u32>()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let host_key_path = dir.join("host.key");
            let trust_path = dir.join("trust.json");

            let host1 = E2eCore::new_with_paths(
                10,
                "room-alpha".to_string(),
                Some(host_key_path.clone()),
                None,
            );
            let guest = E2eCore::new_with_paths(
                20,
                "room-alpha".to_string(),
                None,
                Some(trust_path.clone()),
            );
            guest.record_peer_endpoint(10, "10.144.144.1".to_string());
            establish(&host1, &guest);

            // Host restarts with the same persisted Ed25519 key under a NEW random PeerId.
            let host2 = E2eCore::new_with_paths(
                99,
                "room-alpha".to_string(),
                Some(host_key_path.clone()),
                None,
            );
            guest.on_peer_disconnected(10);
            guest.record_peer_endpoint(99, "10.144.144.1".to_string());
            let (s2, e2, o2) = host2.build_offer(20);
            let (r2, _) = guest.handle_offer(&o2, Some(99)).unwrap();
            host2.accept_response(20, &s2, &e2, &r2, None).unwrap();

            // Another node claims 10.144.144.1 in the same room with a DIFFERENT key
            // (host lost key or MITM): must be rejected and surfaced as an alert.
            let rogue = E2eCore::new_with_paths(105, "room-alpha".to_string(), None, None);
            guest.on_peer_disconnected(99);
            guest.record_peer_endpoint(105, "10.144.144.1".to_string());
            let (_, _, rogue_offer) = rogue.build_offer(20);
            assert!(guest.handle_offer(&rogue_offer, Some(105)).is_err());
            let status = guest.get_e2e_status();
            assert_eq!(status.alerts.len(), 1);
            assert_eq!(status.alerts[0].reason, "endpoint_identity_changed");

            // A different room sharing the same trust file is unaffected.
            let guest_other = E2eCore::new_with_paths(
                20,
                "room-beta".to_string(),
                None,
                Some(trust_path.clone()),
            );
            let host_other = E2eCore::new_with_paths(105, "room-beta".to_string(), None, None);
            guest_other.record_peer_endpoint(105, "10.144.144.1".to_string());
            establish(&host_other, &guest_other);

            // Explicit endpoint trust reset in room-alpha allows re-pinning rogue
            // without wiping room-beta's persisted pin.
            let reset = guest.reset_trust(None, Some("10.144.144.1"), false);
            assert!(reset.ok && reset.cleared && reset.cleared_count > 0 && reset.persisted);
            let (rs, re, ro) = rogue.build_offer(20);
            let (rr, _) = guest.handle_offer(&ro, Some(105)).unwrap();
            rogue.accept_response(20, &rs, &re, &rr, None).unwrap();

            let stored = match load_trust_file_checked(&trust_path) {
                TrustLoadOutcome::Loaded(map) => map,
                other => panic!("expected valid persisted trust file, got {other:?}"),
            };
            assert!(stored.contains_key("room-beta"));
            std::fs::remove_dir_all(&dir).ok();
        }

        #[test]
        fn trust_file_corruption_preserves_file_and_blocks_auto_tofu() {
            let dir = std::env::temp_dir().join(format!(
                "e2e-corrupt-trust-{}-{}",
                std::process::id(),
                rand::random::<u32>()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let trust_path = dir.join("trust.json");
            let corrupt_raw = b"{\"room-alpha\": {\"10.144.144.1\": \"deadbeef";
            std::fs::write(&trust_path, corrupt_raw).unwrap();

            let host = E2eCore::new_with_paths(10, "room-alpha".to_string(), None, None);
            let guest = E2eCore::new_with_paths(
                20,
                "room-alpha".to_string(),
                None,
                Some(trust_path.clone()),
            );
            assert!(guest.trust_store_error().is_some());
            guest.record_peer_endpoint(10, "10.144.144.1".to_string());
            let (_, _, offer) = host.build_offer(20);
            assert!(guest.handle_offer(&offer, Some(10)).is_err());

            // Corrupted file MUST remain byte-for-byte untouched on disk.
            assert_eq!(std::fs::read(&trust_path).unwrap(), corrupt_raw);
            // Resetting trust must NOT overwrite the corrupted file either.
            let bad_reset = guest.reset_trust(None, None, true);
            assert!(!bad_reset.ok && !bad_reset.cleared && !bad_reset.persisted);
            assert_eq!(bad_reset.status, "trust_store_corrupted");
            assert_eq!(std::fs::read(&trust_path).unwrap(), corrupt_raw);

            let status = guest.get_e2e_status();
            assert!(!status.trust_store_error.is_empty());
            assert!(status
                .alerts
                .iter()
                .any(|a| a.reason == "trust_store_corrupted"));
            std::fs::remove_dir_all(&dir).ok();
        }

        #[test]
        fn trust_file_empty_and_legacy_v1_and_write_failure_handling() {
            let dir = std::env::temp_dir().join(format!(
                "e2e-trust-edge-{}-{}",
                std::process::id(),
                rand::random::<u32>()
            ));
            std::fs::create_dir_all(&dir).unwrap();

            // 1. Empty / truncated file treated as corrupted, not first-start
            let empty_trust = dir.join("empty-trust.json");
            std::fs::write(&empty_trust, b"").unwrap();
            let guest_empty = E2eCore::new_with_paths(
                20,
                "room-empty".to_string(),
                None,
                Some(empty_trust.clone()),
            );
            assert!(guest_empty.trust_store_error().is_some());
            let host = E2eCore::new_with_paths(10, "room-empty".to_string(), None, None);
            let (_, _, offer) = host.build_offer(20);
            assert!(guest_empty.handle_offer(&offer, Some(10)).is_err());
            assert_eq!(std::fs::read(&empty_trust).unwrap(), b"");

            // 2. Legacy v1 flat JSON map loads cleanly and pins are enforced
            let legacy_trust = dir.join("legacy-trust.json");
            let expected_hex = encode_hex32(host.identity.as_ref().unwrap().public_key());
            std::fs::write(
                &legacy_trust,
                serde_json::json!({ "room-legacy": { "10.144.144.1": expected_hex } }).to_string(),
            )
            .unwrap();
            let host_legacy = E2eCore::new_with_paths(10, "room-legacy".to_string(), None, None);
            let guest_legacy = E2eCore::new_with_paths(
                20,
                "room-legacy".to_string(),
                None,
                Some(legacy_trust.clone()),
            );
            assert!(guest_legacy.trust_store_error().is_none());
            guest_legacy.record_peer_endpoint(10, "10.144.144.1".to_string());
            let (_, _, wrong_key_offer) = host_legacy.build_offer(20);
            assert!(guest_legacy.handle_offer(&wrong_key_offer, Some(10)).is_err());

            // 3. Write failure (trust path is an existing directory) is reported and fails closed
            let dir_as_file = dir.join("unwritable-target");
            std::fs::create_dir_all(&dir_as_file).unwrap();
            let guest_unreadable = E2eCore::new_with_paths(
                20,
                "room-dir".to_string(),
                None,
                Some(dir_as_file.clone()),
            );
            assert!(guest_unreadable.trust_store_error().is_some());
            assert!(save_trust_file_checked(&dir_as_file, &BTreeMap::new()).is_err());

            std::fs::remove_dir_all(&dir).ok();
        }

        #[test]
        fn identity_key_corruption_preserves_file_and_fails_closed() {
            let dir = std::env::temp_dir().join(format!(
                "e2e-corrupt-key-{}-{}",
                std::process::id(),
                rand::random::<u32>()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let key_path = dir.join("identity.key");
            let corrupt_bytes = b"not-a-valid-pkcs8-ed25519-key";
            std::fs::write(&key_path, corrupt_bytes).unwrap();

            let broken = E2eCore::new_with_paths(
                10,
                "room-key".to_string(),
                Some(key_path.clone()),
                None,
            );
            assert!(broken.identity_error().is_some());
            assert!(broken.local_identity_fingerprint().is_empty());
            assert!(broken.try_build_offer(20).is_err());

            // Inbound offer must also be rejected when local identity is broken
            let peer = E2eCore::new_with_paths(20, "room-key".to_string(), None, None);
            let (_, _, offer) = peer.build_offer(10);
            assert!(broken.handle_offer(&offer, Some(20)).is_err());

            // Relay attestation must not be signed with a fabricated key
            let att = broken.sign_relay_attestation(true, 1);
            assert!(!att.authorized);
            assert!(att.signature.is_empty());
            assert!(verify_relay_attestation(&att, "room-key", 10).is_none());

            // Corrupted private key file MUST remain untouched on disk
            assert_eq!(std::fs::read(&key_path).unwrap(), corrupt_bytes);

            let status = broken.get_e2e_status();
            assert!(!status.identity_error.is_empty());
            assert!(status
                .alerts
                .iter()
                .any(|a| a.reason == "local_identity_key_error"));

            // Healthy first-run creation still persists and reloads identically across restarts
            let good_key = dir.join("good-identity.key");
            let n1 = E2eCore::new_with_paths(11, "room-key".to_string(), Some(good_key.clone()), None);
            let n2 = E2eCore::new_with_paths(12, "room-key".to_string(), Some(good_key.clone()), None);
            assert!(n1.identity_error().is_none());
            assert_eq!(n1.local_identity_fingerprint(), n2.local_identity_fingerprint());

            std::fs::remove_dir_all(&dir).ok();
        }

        #[test]
        fn reset_trust_persistence_failures_preserve_old_trust_and_report_exact_status() {
            let dir = std::env::temp_dir().join(format!(
                "e2e-reset-tx-{}-{}",
                std::process::id(),
                rand::random::<u32>()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let host_key = dir.join("host.key");
            let trust_path = dir.join("trust.json");

            let host = E2eCore::new_with_paths(10, "room-tx".to_string(), Some(host_key.clone()), None);
            let guest = E2eCore::new_with_paths(20, "room-tx".to_string(), None, Some(trust_path.clone()));
            guest.record_peer_endpoint(10, "10.144.144.1".to_string());
            establish(&host, &guest);

            // Also seed another room in the same trust file to prove isolation
            let other_host = E2eCore::new_with_paths(30, "room-keep".to_string(), None, None);
            let other_guest = E2eCore::new_with_paths(40, "room-keep".to_string(), None, Some(trust_path.clone()));
            other_guest.record_peer_endpoint(30, "10.144.144.1".to_string());
            establish(&other_host, &other_guest);

            // 1. Invalid argument rejected
            let invalid = guest.reset_trust(None, None, false);
            assert!(!invalid.ok && invalid.status == "invalid_argument" && !invalid.persisted);

            // 2. Non-existent target returns ok=true, status="no_change", cleared=false
            let missing = guest.reset_trust(None, Some("10.144.144.99"), false);
            assert!(missing.ok && !missing.cleared && missing.status == "no_change" && missing.persisted);

            // 3. Injected temp-create, write/sync, and Windows replace failures:
            //    MUST report ok=false, persisted=false, cleared=false AND preserve old pin in memory & disk!
            let rogue = E2eCore::new_with_paths(99, "room-tx".to_string(), None, None);
            for (fault, expected_status) in [
                (SaveTrustFault::TempCreateFail, "trust_store_temp_create_failed"),
                (SaveTrustFault::WriteSyncFail, "trust_store_write_failed"),
                (SaveTrustFault::ReplaceFail, "trust_store_replace_failed"),
            ] {
                guest.set_save_trust_fault(fault);
                let res = guest.reset_trust(None, Some("10.144.144.1"), false);
                assert!(!res.ok && !res.cleared && !res.persisted, "{res:?}");
                assert_eq!(res.status, expected_status);
                assert!(!res.error.is_empty());

                // Old trust MUST still reject rogue in memory!
                guest.record_peer_endpoint(99, "10.144.144.1".to_string());
                let (_, _, rogue_offer) = rogue.build_offer(20);
                assert!(guest.handle_offer(&rogue_offer, Some(99)).is_err());

                // Restarting guest from disk MUST still load the intact old pin and reject rogue!
                let restarted = E2eCore::new_with_paths(21, "room-tx".to_string(), None, Some(trust_path.clone()));
                restarted.record_peer_endpoint(99, "10.144.144.1".to_string());
                let (_, _, rogue_offer2) = rogue.build_offer(21);
                assert!(restarted.handle_offer(&rogue_offer2, Some(99)).is_err());
            }

            // 4. Clear fault -> reset succeeds, persists to disk, repeat reset returns no_change,
            //    restarted guest no longer holds old pin, and room-keep is untouched!
            guest.set_save_trust_fault(SaveTrustFault::None);
            let ok_res = guest.reset_trust(None, Some("10.144.144.1"), false);
            assert!(ok_res.ok && ok_res.cleared && ok_res.persisted && ok_res.status == "ok", "{ok_res:?}");
            let repeat = guest.reset_trust(None, Some("10.144.144.1"), false);
            assert!(repeat.ok && !repeat.cleared && repeat.status == "no_change" && repeat.persisted);

            let restarted_after = E2eCore::new_with_paths(22, "room-tx".to_string(), None, Some(trust_path.clone()));
            restarted_after.record_peer_endpoint(99, "10.144.144.1".to_string());
            let (rs, re, ro) = rogue.build_offer(22);
            let (rr, _) = restarted_after.handle_offer(&ro, Some(99)).unwrap();
            rogue.accept_response(22, &rs, &re, &rr, None).unwrap();

            // Clear whole room -> room-keep remains on disk
            let room_clear = restarted_after.reset_trust(None, None, true);
            assert!(room_clear.ok && room_clear.cleared && room_clear.persisted);
            let disk = match load_trust_file_checked(&trust_path) {
                TrustLoadOutcome::Loaded(m) => m,
                other => panic!("expected loaded map, got {other:?}"),
            };
            assert!(!disk.contains_key("room-tx"));
            assert!(disk.contains_key("room-keep"));

            std::fs::remove_dir_all(&dir).ok();
        }

        #[test]
        fn reset_trust_and_concurrent_handshake_do_not_deadlock() {
            let dir = std::env::temp_dir().join(format!(
                "e2e-reset-conc-{}-{}",
                std::process::id(),
                rand::random::<u32>()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let trust_path = dir.join("trust.json");
            let host = Arc::new(E2eCore::new_with_paths(10, "room-conc".to_string(), None, None));
            let guest = Arc::new(E2eCore::new_with_paths(20, "room-conc".to_string(), None, Some(trust_path)));
            guest.record_peer_endpoint(10, "10.144.144.1".to_string());
            establish(&host, &guest);

            let g1 = guest.clone();
            let g2 = guest.clone();
            let h1 = host.clone();
            let t1 = std::thread::spawn(move || {
                for _ in 0..20 {
                    let res = g1.reset_trust(None, Some("10.144.144.1"), false);
                    assert!(res.ok);
                }
            });
            let t2 = std::thread::spawn(move || {
                for _ in 0..20 {
                    let (_, _, offer) = h1.build_offer(20);
                    let _ = g2.handle_offer(&offer, Some(10));
                }
            });
            t1.join().unwrap();
            t2.join().unwrap();
            std::fs::remove_dir_all(&dir).ok();
        }

        #[test]
        fn record_peer_endpoint_and_reset_trust_interleaving_stays_consistent() {
            use std::sync::atomic::{AtomicBool, Ordering as AtmOrd};
            let dir = std::env::temp_dir().join(format!(
                "e2e-ep-reset-race-{}-{}",
                std::process::id(),
                rand::random::<u32>()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let trust_path = dir.join("trust.json");
            let room = "room-ep-race".to_string();

            // Case 1: Reset enters disk-write phase while routing thread concurrently calls
            // `record_peer_endpoint` for the same peer. `record_peer_endpoint` MUST wait on
            // `handshake_state` and NEVER resurrect the cleared pin in memory or on disk.
            let host = Arc::new(E2eCore::new_with_paths(10, room.clone(), None, None));
            let guest = Arc::new(E2eCore::new_with_paths(
                20,
                room.clone(),
                None,
                Some(trust_path.clone()),
            ));
            guest.record_peer_endpoint(10, "10.144.144.1".to_string());
            establish(&host, &guest);
            assert!(guest.endpoint_pins.contains_key(&(room.clone(), "10.144.144.1".to_string())));

            let reset_in_disk = Arc::new(AtomicBool::new(false));
            let ep_entered = Arc::new(AtomicBool::new(false));
            let ep_done = Arc::new(AtomicBool::new(false));
            let hook_in = reset_in_disk.clone();
            let hook_ep_done = ep_done.clone();
            guest.set_before_trust_disk_write_hook(Some(Arc::new(move || {
                hook_in.store(true, AtmOrd::SeqCst);
                std::thread::sleep(Duration::from_millis(60));
                assert!(
                    !hook_ep_done.load(AtmOrd::SeqCst),
                    "record_peer_endpoint must block behind handshake_state during reset_trust"
                );
            })));

            let g_reset = guest.clone();
            let t_reset = std::thread::spawn(move || g_reset.reset_trust(Some(10), Some("10.144.144.1"), false));
            while !reset_in_disk.load(AtmOrd::SeqCst) {
                std::thread::yield_now();
            }
            let g_ep = guest.clone();
            let ep_entered_t = ep_entered.clone();
            let ep_done_t = ep_done.clone();
            let t_ep = std::thread::spawn(move || {
                ep_entered_t.store(true, AtmOrd::SeqCst);
                g_ep.record_peer_endpoint(10, "10.144.144.1".to_string());
                ep_done_t.store(true, AtmOrd::SeqCst);
            });
            while !ep_entered.load(AtmOrd::SeqCst) {
                std::thread::yield_now();
            }
            let reset_resp = t_reset.join().unwrap();
            t_ep.join().unwrap();
            guest.set_before_trust_disk_write_hook(None);
            assert!(reset_resp.ok && reset_resp.persisted && reset_resp.cleared);
            assert!(guest.endpoint_pins.is_empty(), "old pin must not resurrect in memory");
            let reloaded = E2eCore::new_with_paths(20, room.clone(), None, Some(trust_path.clone()));
            assert!(reloaded.endpoint_pins.is_empty(), "old pin must not resurrect from disk after restart");

            // Case 2: Handshake happens BEFORE endpoint is known, then `record_peer_endpoint`
            // pauses in disk write while `reset_trust` starts concurrently -> reset waits for
            // endpoint write and then clears BOTH memory and disk cleanly.
            let host2 = Arc::new(E2eCore::new_with_paths(10, room.clone(), None, None));
            let guest2 = Arc::new(E2eCore::new_with_paths(
                20,
                room.clone(),
                None,
                Some(trust_path.clone()),
            ));
            establish(&host2, &guest2);
            let ep_in_disk = Arc::new(AtomicBool::new(false));
            let hook_ep_in = ep_in_disk.clone();
            guest2.set_before_trust_disk_write_hook(Some(Arc::new(move || {
                hook_ep_in.store(true, AtmOrd::SeqCst);
                std::thread::sleep(Duration::from_millis(50));
            })));
            let g2_ep = guest2.clone();
            let t2_ep = std::thread::spawn(move || g2_ep.record_peer_endpoint(10, "10.144.144.1".to_string()));
            while !ep_in_disk.load(AtmOrd::SeqCst) {
                std::thread::yield_now();
            }
            // Clear hook before reset_trust writes so only record_peer_endpoint sleeps
            guest2.set_before_trust_disk_write_hook(None);
            let g2_reset = guest2.clone();
            let t2_reset = std::thread::spawn(move || g2_reset.reset_trust(None, Some("10.144.144.1"), false));
            t2_ep.join().unwrap();
            let r2 = t2_reset.join().unwrap();
            assert!(r2.ok && r2.persisted && r2.cleared);
            assert!(guest2.endpoint_pins.is_empty());
            let reloaded2 = E2eCore::new_with_paths(20, room.clone(), None, Some(trust_path.clone()));
            assert!(reloaded2.endpoint_pins.is_empty(), "reset after delayed endpoint pin must clear disk");

            // Case 3: `record_peer_endpoint` write failure revokes session & does not leak endpoint pin
            let host3 = Arc::new(E2eCore::new_with_paths(10, room.clone(), None, None));
            let guest3 = Arc::new(E2eCore::new_with_paths(
                20,
                room.clone(),
                None,
                Some(trust_path.clone()),
            ));
            establish(&host3, &guest3);
            guest3.set_save_trust_fault(SaveTrustFault::WriteSyncFail);
            guest3.record_peer_endpoint(10, "10.144.144.1".to_string());
            assert!(guest3.endpoint_pins.is_empty(), "failed write must not leave endpoint pin in memory");
            assert!(!guest3.sessions.contains_key(&10), "unpersisted session must be revoked");
            assert!(guest3.get_e2e_status().alerts.iter().any(|a| a.reason == "trust_store_write_failed"));
            guest3.set_save_trust_fault(SaveTrustFault::None);

            // Case 4: Same-endpoint identity change alert vs reset + imposter replacement + restart
            let host4 = Arc::new(E2eCore::new_with_paths(10, room.clone(), None, None));
            let guest4 = Arc::new(E2eCore::new_with_paths(
                20,
                room.clone(),
                None,
                Some(trust_path.clone()),
            ));
            guest4.record_peer_endpoint(10, "10.144.144.1".to_string());
            establish(&host4, &guest4);
            let host_new_key = Arc::new(E2eCore::new_with_paths(11, room.clone(), None, None));
            guest4.record_peer_endpoint(11, "10.144.144.1".to_string());
            let (_, _, bad_offer) = host_new_key.build_offer(20);
            assert!(guest4.handle_offer(&bad_offer, Some(11)).is_err());
            assert!(guest4.get_e2e_status().alerts.iter().any(|a| a.endpoint_hint == "10.144.144.1"));

            // Fail replace during reset -> old pin & rejection MUST remain intact
            guest4.set_save_trust_fault(SaveTrustFault::ReplaceFail);
            let bad_reset = guest4.reset_trust(None, Some("10.144.144.1"), false);
            assert!(!bad_reset.ok && !bad_reset.persisted && bad_reset.status == "trust_store_replace_failed");
            let (_, _, bad_offer2) = host_new_key.build_offer(20);
            assert!(guest4.handle_offer(&bad_offer2, Some(11)).is_err());
            guest4.set_save_trust_fault(SaveTrustFault::None);

            // Clean reset -> new identity accepted & persists across restart
            let good_reset = guest4.reset_trust(None, Some("10.144.144.1"), false);
            assert!(good_reset.ok && good_reset.persisted && good_reset.cleared);
            establish(&host_new_key, &guest4);
            let reloaded4 = E2eCore::new_with_paths(20, room.clone(), None, Some(trust_path.clone()));
            assert_eq!(
                reloaded4.endpoint_pins.get(&(room.clone(), "10.144.144.1".to_string())).map(|v| *v),
                Some(*host_new_key.identity.as_ref().unwrap().public_key())
            );

            // Case 5: High-concurrency multi-thread stress (6 threads x 40 rounds):
            // concurrent double reset + endpoint sync + bidirectional handshake + disconnect + status
            let host_stress = Arc::new(E2eCore::new_with_paths(10, room.clone(), None, None));
            let guest_stress = Arc::new(E2eCore::new_with_paths(
                20,
                room.clone(),
                None,
                Some(trust_path.clone()),
            ));
            let barrier = Arc::new(std::sync::Barrier::new(6));
            let mut joins = Vec::new();
            for tid in 0..6u32 {
                let g = guest_stress.clone();
                let h = host_stress.clone();
                let b = barrier.clone();
                joins.push(std::thread::spawn(move || {
                    b.wait();
                    for round in 0..40u32 {
                        match tid {
                            0 => { let r = g.reset_trust(None, Some("10.144.144.1"), false); assert!(r.ok); }
                            1 => { let r = g.reset_trust(None, None, true); assert!(r.ok); }
                            2 => { g.record_peer_endpoint(10, "10.144.144.1".to_string()); }
                            3 => {
                                let (sec, eph, offer) = h.build_offer(20);
                                if let Ok((resp, _)) = g.handle_offer(&offer, Some(10)) {
                                    let _ = h.accept_response(20, &sec, &eph, &resp, None);
                                }
                            }
                            4 => {
                                let (sec, eph, offer) = g.build_offer(10);
                                if let Ok((resp, _)) = h.handle_offer(&offer, Some(20)) {
                                    let _ = g.accept_response(10, &sec, &eph, &resp, None);
                                }
                            }
                            _ => {
                                if round % 3 == 0 {
                                    g.on_peer_disconnected(10);
                                } else {
                                    let _ = g.get_e2e_status();
                                }
                            }
                        }
                    }
                }));
            }
            for j in joins {
                j.join().unwrap();
            }

            // Verify memory == disk snapshot consistency immediately after stress storm!
            let mem_pins = guest_stress.snapshot_room_endpoint_pins();
            let disk_reloaded = E2eCore::new_with_paths(20, room.clone(), None, Some(trust_path.clone()));
            let disk_pins = disk_reloaded.snapshot_room_endpoint_pins();
            assert_eq!(mem_pins, disk_pins, "memory and disk endpoint pins MUST match after concurrency storm");

            // Final clean room reset -> both memory & disk completely empty after restart
            let final_reset = guest_stress.reset_trust(None, None, true);
            assert!(final_reset.ok && final_reset.persisted);
            assert!(guest_stress.endpoint_pins.is_empty());
            let disk_final = E2eCore::new_with_paths(20, room, None, Some(trust_path));
            assert!(disk_final.endpoint_pins.is_empty());
            std::fs::remove_dir_all(&dir).ok();
        }

        #[test]
        fn relay_auth_attestation_rejects_forgery_wrong_room_and_wrong_peer() {
            let relay = E2eCore::new(42, "room-one".to_string());
            let att = relay.sign_relay_attestation(true, 7);
            assert_eq!(
                verify_relay_attestation(&att, "room-one", 42),
                Some(*relay.identity.as_ref().unwrap().public_key())
            );
            assert!(verify_relay_attestation(&att, "room-two", 42).is_none());
            assert!(verify_relay_attestation(&att, "room-one", 43).is_none());

            let mut flipped = att.clone();
            flipped.authorized = false;
            assert!(verify_relay_attestation(&flipped, "room-one", 42).is_none());

            let mut replayed_epoch = att.clone();
            replayed_epoch.epoch = 8;
            assert!(verify_relay_attestation(&replayed_epoch, "room-one", 42).is_none());

            let mut bad_sig = att;
            bad_sig.signature[0] ^= 0xFF;
            assert!(verify_relay_attestation(&bad_sig, "room-one", 42).is_none());
        }

        #[test]
        fn direction_keys_differ_and_derive_deterministically() {
            let shared = [7u8; 32];
            let salt = b"fixed transcript".to_vec();
            let (a1, a2) = derive_direction_keys(&shared, &salt).unwrap();
            let (b1, b2) = derive_direction_keys(&shared, &salt).unwrap();
            assert_eq!(a1, b1);
            assert_eq!(a2, b2);
            assert_ne!(a1, a2);
        }

        #[test]
        fn aged_session_refuses_seal_until_rekeyed() {
            let mut a = make_core(1);
            let b = make_core(2);
            establish(&a, &b);
            let mut msg = packet(b"fresh");
            assert!(a.seal_if_established(&mut msg, 2));

            // pretend the session has been up for longer than the rekey age:
            // the guard loop will then re-handshake and replace it
            a.rekey_after = Duration::from_secs(0);
            let mut stale = packet(b"stale");
            assert!(!a.seal_if_established(&mut stale, 2));

            // a fresh handshake produces a session that seals again; the old
            // session on b is replaced by arbitration (same exchange, keys ok)
            a.rekey_after = Duration::from_secs(REKEY_AFTER_SECS);
            establish(&a, &b);
            let mut renewed = packet(b"renewed");
            assert!(a.seal_if_established(&mut renewed, 2));
            assert!(b.try_unseal(&mut renewed, 1).is_ok());
            assert_eq!(renewed.payload(), b"renewed");
        }

        #[test]
        fn pins_do_not_leak_across_rooms() {
            // rooms are isolated by construction (one E2eCore per room), and
            // the pin key carries the room name as defense in depth for a
            // future shared-core refactor: the same peer id in a different
            // room pins independently, so identical ids in two rooms never
            // reject each other's legitimate identities
            let a1 = make_core(1);
            let b1 = make_core(2);
            establish(&a1, &b1); // pins (test-room, 1) on b1

            let a2 = E2eCore::new(1, "other-room".to_string());
            let b2 = E2eCore::new(2, "other-room".to_string());
            // peer 1 restarted into the other room with a fresh identity: the
            // room-2 pair must handshake cleanly
            establish(&a2, &b2);
            // while the room-1 impostor check still holds on b1
            let impostor = E2eCore::new(1, "test-room".to_string());
            let (_, _, offer) = impostor.build_offer(2);
            assert!(b1.handle_offer(&offer, None).is_err());
        }

        #[test]
        fn offer_with_mismatched_transport_source_is_rejected() {
            // an offer whose body claims a peer id different from where the
            // RPC actually arrived from must be refused before any pin or
            // session state is created — even with a valid signature for the
            // claimed id
            let b = make_core(2);
            let (_, _, offer) = make_core(1).build_offer(2);
            let before_sessions = b.sessions.len();
            let before_pins = b.pinned_identity.len();
            assert!(b.handle_offer(&offer, Some(99)).is_err());
            assert_eq!(b.sessions.len(), before_sessions);
            assert_eq!(b.pinned_identity.len(), before_pins);
            // the same offer with the true source still succeeds
            let (_, _, offer) = make_core(1).build_offer(2);
            assert!(b.handle_offer(&offer, Some(1)).is_ok());
        }

        #[test]
        fn forged_peer_id_flood_is_bounded_by_table_caps() {
            // each forged offer used to leave one permanent session and one
            // permanent pin; at capacity the tables refuse new claimants
            let b = make_core(2);
            let a1 = make_core(1000);
            // peer 1000 always offers through a1 so its attempt ids are
            // strictly increasing within one instance
            let (_, _, offer_1000) = a1.build_offer(2);
            assert!(b.handle_offer(&offer_1000, Some(1000)).is_ok());
            let (_, _, offer_1001) = make_core(1001).build_offer(2);
            assert!(b.handle_offer(&offer_1001, Some(1001)).is_ok());
            assert_eq!(b.sessions.len(), 2);
            // shrink the cap below the current table size: a new claimant is
            // declined, while a re-offer from an existing session peer (the
            // legitimate rekey path) is not a new claimant and still works
            b.set_session_cap(Some(2));
            let (_, _, offer_2000) = make_core(2000).build_offer(2);
            assert!(b.handle_offer(&offer_2000, Some(2000)).is_err());
            // same initiator, strictly higher attempt id: passes the cap
            let (_, _, offer_1000b) = a1.build_offer(2);
            assert!(b.handle_offer(&offer_1000b, Some(1000)).is_ok());
        }

        #[test]
        fn stale_offer_attempt_is_rejected_until_disconnect_clears_it() {
            let a = make_core(1);
            let b = make_core(2);
            let (secret1, eph1, offer1) = a.build_offer(2);
            let (resp1, _) = b.handle_offer(&offer1, Some(1)).unwrap();
            a.accept_response(2, &secret1, &eph1, &resp1, None).unwrap();

            // replay the exact same signed offer: the attempt watermark must
            // reject it instead of running the exchange again
            assert!(b.handle_offer(&offer1, Some(1)).is_err());

            // a NEW offer with a higher attempt id passes
            let (secret2, eph2, offer2) = a.build_offer(2);
            assert!(offer2.attempt_id > offer1.attempt_id);
            let (resp2, _) = b.handle_offer(&offer2, Some(1)).unwrap();
            a.accept_response(2, &secret2, &eph2, &resp2, None).unwrap();
            let mut msg = packet(b"live");
            assert!(a.seal_if_established(&mut msg, 2));
            assert!(b.try_unseal(&mut msg, 1).is_ok());

            // after a disconnect the watermark is cleared, so a restarted
            // initiator (counter back at zero / lower id) can rebind
            b.on_peer_disconnected(1);
            let (secret3, eph3, offer3) = a.build_offer(2);
            let (resp3, _) = b.handle_offer(&offer3, Some(1)).unwrap();
            a.accept_response(2, &secret3, &eph3, &resp3, None).unwrap();
            let mut msg = packet(b"rebound");
            assert!(a.seal_if_established(&mut msg, 2));
            assert!(b.try_unseal(&mut msg, 1).is_ok());
            let _ = (eph3,);
        }

        #[test]
        fn diverged_session_is_discarded_after_repeated_failures() {
            // simulate the race fallout: a holds keys that cannot open b's
            // envelopes. after MAX_CONSECUTIVE_DECRYPT_FAILURES the broken
            // session must be dropped so a fresh handshake can repair, instead
            // of silently eating traffic until the age rekey
            let a = make_core(1);
            let b = make_core(2);
            establish(&a, &b);

            // splice a session whose open key belongs to a different exchange
            let (to_initiator, to_responder) = {
                let bogus_pub: [u8; 32] = [9u8; 32];
                let secret = StaticSecret::random_from_rng(rand::thread_rng());
                derive_direction_keys(
                    &secret
                        .diffie_hellman(&PublicKey::from(bogus_pub))
                        .to_bytes(),
                    b"unrelated",
                )
                .unwrap()
            };
            let diverged = make_session(2, 1, to_initiator, to_responder, 1);
            a.sessions.insert(2, diverged);

            for i in 0..MAX_CONSECUTIVE_DECRYPT_FAILURES {
                let mut msg = packet(b"from-b");
                assert!(b.seal_if_established(&mut msg, 1));
                let ret = a.try_unseal(&mut msg, 2);
                if i + 1 < MAX_CONSECUTIVE_DECRYPT_FAILURES {
                    assert!(matches!(ret, Err(Error::DecryptionFailed)));
                } else {
                    // threshold reached: session discarded, repair signal out
                    assert!(matches!(ret, Err(Error::SessionStale(2))));
                }
            }
            assert!(!a.sessions.contains_key(&2));
            // a normal re-establishment repairs the pair
            establish(&a, &b);
            let mut msg = packet(b"repaired");
            assert!(a.seal_if_established(&mut msg, 2));
            assert!(b.try_unseal(&mut msg, 1).is_ok());
        }
    }
}

#[cfg(not(feature = "wireguard"))]
mod stub {
    use super::Error;
    use crate::{
        common::{global_ctx::ArcGlobalCtx, PeerId},
        peers::peer_rpc::PeerRpcManager,
        proto::{
            api::instance::{GetE2eStatusResponse, ResetE2eTrustResponse},
            peer_rpc::RelayAuthAttestation,
        },
        tunnel::packet_def::ZCPacket,
    };
    use std::sync::{Arc, Weak};

    pub fn verify_relay_attestation(
        _att: &RelayAuthAttestation,
        _expected_room: &str,
        _expected_peer_id: PeerId,
    ) -> Option<[u8; 32]> {
        None
    }

    // ring and x25519 only ship with the wireguard feature; without them
    // there is nothing to seal and nothing can arrive enveloped, so the
    // manager degrades to pass-through and the packet flow matches .11
    pub struct E2eSessionManager;

    impl E2eSessionManager {
        pub fn new(
            _my_peer_id: PeerId,
            _peer_rpc_mgr: Weak<PeerRpcManager>,
            _global_ctx: ArcGlobalCtx,
        ) -> Self {
            E2eSessionManager
        }

        pub fn register_rpc_service(self: &Arc<Self>) {}

        pub fn seal_if_established(&self, _msg: &mut ZCPacket, _dst_peer_id: PeerId) -> bool {
            false
        }

        pub fn try_unseal(&self, _msg: &mut ZCPacket, _from_peer_id: PeerId) -> Result<(), Error> {
            Ok(())
        }

        pub fn on_peer_disconnected(&self, _peer_id: PeerId) {}

        pub fn retain_live_peers(&self, _live: &std::collections::HashSet<PeerId>) {}

        pub fn local_identity_fingerprint(&self) -> String {
            String::new()
        }

        pub fn sign_relay_attestation(&self, authorized: bool, epoch: u64) -> RelayAuthAttestation {
            RelayAuthAttestation {
                authorized,
                epoch,
                ..Default::default()
            }
        }

        pub fn record_peer_endpoint(&self, _peer_id: PeerId, _endpoint_hint: String) {}

        pub fn verify_pinned_identity_if_known(&self, _peer_id: PeerId, _identity: &[u8; 32]) -> bool {
            true
        }

        pub fn get_e2e_status(&self) -> GetE2eStatusResponse {
            GetE2eStatusResponse::default()
        }

        pub fn reset_trust(
            &self,
            _peer_id: Option<PeerId>,
            _endpoint_hint: Option<&str>,
            _clear_room: bool,
        ) -> ResetE2eTrustResponse {
            ResetE2eTrustResponse {
                cleared: false,
                cleared_count: 0,
                ok: false,
                status: "unsupported".to_string(),
                error: "wireguard/e2e feature disabled".to_string(),
                persisted: false,
            }
        }
    }
}

#[cfg(feature = "wireguard")]
pub use imp::{verify_relay_attestation, E2eSessionManager};
#[cfg(not(feature = "wireguard"))]
pub use stub::{verify_relay_attestation, E2eSessionManager};
