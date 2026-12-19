use anyhow::Context;
use dashmap::DashMap;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use zstd::bulk;

use zerocopy::{AsBytes as _, FromBytes as _};

use crate::common::PeerId;
use crate::tunnel::packet_def::{CompressorAlgo, CompressorTail, ZCPacket, COMPRESSOR_TAIL_SIZE};

const MIN_COMPRESS_PAYLOAD_LEN: usize = 64;
const INCOMPRESSIBLE_STREAK_THRESHOLD: u32 = 8;
const ADAPTIVE_SKIP_WINDOW: u32 = 64;
const MAX_TRACKED_STREAMS: usize = 256;
const STREAM_IDLE_EVICT_MS: u64 = 120_000;

fn monotonic_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdaptiveCompressOutcome {
    Compressed,
    KeptRawAfterAttempt,
    SkippedAdaptive,
    NoOp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CompressStreamKey {
    pub peer_id: PeerId,
    pub traffic_class: u8,
}

struct StreamCompressState {
    incompressible_streak: AtomicU32,
    skip_remaining: AtomicU32,
    last_used_ms: AtomicU64,
}

impl StreamCompressState {
    fn new(now_ms: u64) -> Self {
        Self {
            incompressible_streak: AtomicU32::new(0),
            skip_remaining: AtomicU32::new(0),
            last_used_ms: AtomicU64::new(now_ms),
        }
    }
}

/// Wire-compatible adaptive wrapper over `DefaultCompressor` with bounded per-peer
/// and per-traffic-class state isolation.
///
/// High-entropy TLS streams to one peer skip Zstd after consecutive incompressible
/// packets without affecting compressible traffic to other peers or traffic classes.
pub struct AdaptiveCompressor {
    enabled: bool,
    streams: DashMap<CompressStreamKey, Arc<StreamCompressState>>,
}

impl Default for AdaptiveCompressor {
    fn default() -> Self {
        Self::from_env()
    }
}

impl AdaptiveCompressor {
    pub fn from_env() -> Self {
        let enabled = std::env::var("ET_TERRALINK_ADAPTIVE_COMPRESS")
            .map(|v| v != "0")
            .unwrap_or(true);
        Self::new(enabled)
    }

    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            streams: DashMap::new(),
        }
    }

    fn stream_state(&self, key: CompressStreamKey) -> Arc<StreamCompressState> {
        let now_ms = monotonic_ms();
        if let Some(existing) = self.streams.get(&key) {
            existing.last_used_ms.store(now_ms, Ordering::Relaxed);
            return existing.clone();
        }
        if self.streams.len() >= MAX_TRACKED_STREAMS {
            self.evict_stale(now_ms);
        }
        let entry = self
            .streams
            .entry(key)
            .or_insert_with(|| Arc::new(StreamCompressState::new(now_ms)));
        entry.last_used_ms.store(now_ms, Ordering::Relaxed);
        entry.clone()
    }

    fn evict_stale(&self, now_ms: u64) {
        self.streams.retain(|_, st| {
            now_ms.saturating_sub(st.last_used_ms.load(Ordering::Relaxed)) <= STREAM_IDLE_EVICT_MS
        });
        if self.streams.len() >= MAX_TRACKED_STREAMS {
            // Bounded capacity cap: evict oldest entry if still full.
            if let Some(oldest_key) = self
                .streams
                .iter()
                .min_by_key(|e| e.value().last_used_ms.load(Ordering::Relaxed))
                .map(|e| *e.key())
            {
                self.streams.remove(&oldest_key);
            }
        }
    }

    #[cfg(test)]
    pub fn tracked_stream_count(&self) -> usize {
        self.streams.len()
    }

    pub async fn compress_adaptive_for(
        &self,
        peer_id: PeerId,
        traffic_class: u8,
        zc_packet: &mut ZCPacket,
        compress_algo: CompressorAlgo,
    ) -> Result<AdaptiveCompressOutcome, Error> {
        if matches!(compress_algo, CompressorAlgo::None) {
            return Ok(AdaptiveCompressOutcome::NoOp);
        }
        let Some(pm_header) = zc_packet.peer_manager_header() else {
            return Ok(AdaptiveCompressOutcome::NoOp);
        };
        if pm_header.is_compressed() {
            return Ok(AdaptiveCompressOutcome::NoOp);
        }

        let raw_len = zc_packet.payload().len();
        if !self.enabled {
            let before = zc_packet.payload_len();
            DefaultCompressor::new()
                .compress(zc_packet, compress_algo)
                .await?;
            return Ok(
                if zc_packet
                    .peer_manager_header()
                    .is_some_and(|h| h.is_compressed())
                    && zc_packet.payload_len() < before
                {
                    AdaptiveCompressOutcome::Compressed
                } else {
                    AdaptiveCompressOutcome::KeptRawAfterAttempt
                },
            );
        }

        if raw_len < MIN_COMPRESS_PAYLOAD_LEN {
            return Ok(AdaptiveCompressOutcome::SkippedAdaptive);
        }

        let state = self.stream_state(CompressStreamKey {
            peer_id,
            traffic_class,
        });

        let mut cur = state.skip_remaining.load(Ordering::Relaxed);
        while cur > 0 {
            match state.skip_remaining.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(AdaptiveCompressOutcome::SkippedAdaptive),
                Err(next) => cur = next,
            }
        }

        let tail = CompressorTail::new(compress_algo);
        let compressor = DefaultCompressor::new();
        let buf = compressor
            .compress_raw(zc_packet.payload(), compress_algo)
            .await?;

        let compressed_wire_len = buf.len() + COMPRESSOR_TAIL_SIZE;
        let orig_len = pm_header.len.get() as usize;
        let min_useful_len = if orig_len >= 128 {
            orig_len.saturating_sub((orig_len / 32).max(4))
        } else {
            orig_len
        };

        if compressed_wire_len > min_useful_len {
            let streak = state.incompressible_streak.fetch_add(1, Ordering::AcqRel) + 1;
            if streak >= INCOMPRESSIBLE_STREAK_THRESHOLD {
                state
                    .skip_remaining
                    .store(ADAPTIVE_SKIP_WINDOW, Ordering::Release);
            }
            return Ok(AdaptiveCompressOutcome::KeptRawAfterAttempt);
        }

        state.incompressible_streak.store(0, Ordering::Release);
        state.skip_remaining.store(0, Ordering::Release);

        zc_packet
            .mut_peer_manager_header()
            .unwrap()
            .set_compressed(true);

        let payload_offset = zc_packet.payload_offset();
        zc_packet.mut_inner().truncate(payload_offset);
        zc_packet.mut_inner().extend_from_slice(&buf);
        zc_packet.mut_inner().extend_from_slice(tail.as_bytes());
        Ok(AdaptiveCompressOutcome::Compressed)
    }
}

type Error = anyhow::Error;

#[async_trait::async_trait]
pub trait Compressor {
    async fn compress(
        &self,
        packet: &mut ZCPacket,
        compress_algo: CompressorAlgo,
    ) -> Result<(), Error>;
    async fn decompress(&self, packet: &mut ZCPacket) -> Result<(), Error>;
}

pub struct DefaultCompressor {}

impl Default for DefaultCompressor {
    fn default() -> Self {
        Self::new()
    }
}

impl DefaultCompressor {
    pub fn new() -> Self {
        DefaultCompressor {}
    }

    pub async fn compress_raw(
        &self,
        data: &[u8],
        compress_algo: CompressorAlgo,
    ) -> Result<Vec<u8>, Error> {
        match compress_algo {
            CompressorAlgo::ZstdDefault => CTX_MAP.with(|map_cell| {
                let map = map_cell.borrow();
                let mut ctx_entry = map.entry(compress_algo).or_default();
                ctx_entry.compress(data).with_context(|| {
                    format!(
                        "Failed to compress data with algorithm: {:?}",
                        compress_algo
                    )
                })
            }),
            CompressorAlgo::None => Ok(data.to_vec()),
        }
    }

    pub async fn decompress_raw(
        &self,
        data: &[u8],
        compress_algo: CompressorAlgo,
    ) -> Result<Vec<u8>, Error> {
        match compress_algo {
            CompressorAlgo::ZstdDefault => DCTX_MAP.with(|map_cell| {
                let map = map_cell.borrow();
                let mut ctx_entry = map.entry(compress_algo).or_default();
                for i in 1..=5 {
                    let mut len = data.len() * 2usize.pow(i);
                    if i == 5 && len < 64 * 1024 {
                        len = 64 * 1024; // Ensure a minimum buffer size
                    }
                    match ctx_entry.decompress(data, len) {
                        Ok(buf) => return Ok(buf),
                        Err(e) if e.to_string().contains("buffer is too small") => {
                            continue; // Try with a larger buffer
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                Err(anyhow::anyhow!(
                    "Failed to decompress data after multiple attempts with algorithm: {:?}",
                    compress_algo
                ))
            }),
            CompressorAlgo::None => Ok(data.to_vec()),
        }
    }
}

#[async_trait::async_trait]
impl Compressor for DefaultCompressor {
    async fn compress(
        &self,
        zc_packet: &mut ZCPacket,
        compress_algo: CompressorAlgo,
    ) -> Result<(), Error> {
        if matches!(compress_algo, CompressorAlgo::None) {
            return Ok(());
        }

        let pm_header = zc_packet.peer_manager_header().unwrap();
        if pm_header.is_compressed() {
            return Ok(());
        }

        let tail = CompressorTail::new(compress_algo);
        let buf = self
            .compress_raw(zc_packet.payload(), compress_algo)
            .await?;

        if buf.len() + COMPRESSOR_TAIL_SIZE > pm_header.len.get() as usize {
            // Compressed data is larger than original data, don't compress
            return Ok(());
        }

        zc_packet
            .mut_peer_manager_header()
            .unwrap()
            .set_compressed(true);

        let payload_offset = zc_packet.payload_offset();
        zc_packet.mut_inner().truncate(payload_offset);
        zc_packet.mut_inner().extend_from_slice(&buf);
        zc_packet.mut_inner().extend_from_slice(tail.as_bytes());

        Ok(())
    }

    async fn decompress(&self, zc_packet: &mut ZCPacket) -> Result<(), Error> {
        let pm_header = zc_packet.peer_manager_header().unwrap();
        if !pm_header.is_compressed() {
            return Ok(());
        }

        let payload_len = zc_packet.payload().len();
        if payload_len < COMPRESSOR_TAIL_SIZE {
            return Err(anyhow::anyhow!("Packet too short: {}", payload_len));
        }

        let text_len = payload_len - COMPRESSOR_TAIL_SIZE;

        let tail = CompressorTail::ref_from_suffix(zc_packet.payload())
            .unwrap()
            .clone();

        let algo = tail
            .get_algo()
            .ok_or(anyhow::anyhow!("Unknown algo: {:?}", tail))?;

        let buf = self
            .decompress_raw(&zc_packet.payload()[..text_len], algo)
            .await?;

        if buf.len() != pm_header.len.get() as usize {
            anyhow::bail!(
                "Decompressed length mismatch: decompressed len {} != pm header len {}",
                buf.len(),
                pm_header.len.get()
            );
        }

        zc_packet
            .mut_peer_manager_header()
            .unwrap()
            .set_compressed(false);

        let payload_offset = zc_packet.payload_offset();
        zc_packet.mut_inner().truncate(payload_offset);
        zc_packet.mut_inner().extend_from_slice(&buf);

        Ok(())
    }
}

thread_local! {
    static CTX_MAP: RefCell<DashMap<CompressorAlgo, bulk::Compressor<'static>>> = RefCell::new(DashMap::new());
    static DCTX_MAP: RefCell<DashMap<CompressorAlgo, bulk::Decompressor<'static>>> = RefCell::new(DashMap::new());
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[tokio::test]
    async fn test_compress() {
        let text = b"12345670000000000000000000";
        let mut packet = ZCPacket::new_with_payload(text);
        packet.fill_peer_manager_hdr(0, 0, 0);

        let compressor = DefaultCompressor {};

        println!(
            "Uncompressed packet: {:?}, len: {}",
            packet,
            packet.payload_len()
        );

        compressor
            .compress(&mut packet, CompressorAlgo::ZstdDefault)
            .await
            .unwrap();
        println!(
            "Compressed packet: {:?}, len: {}",
            packet,
            packet.payload_len()
        );
        assert!(packet.peer_manager_header().unwrap().is_compressed());

        compressor.decompress(&mut packet).await.unwrap();
        assert_eq!(packet.payload(), text);
        assert!(!packet.peer_manager_header().unwrap().is_compressed());
    }

    #[tokio::test]
    async fn test_short_text_compress() {
        let text = b"1234";
        let mut packet = ZCPacket::new_with_payload(text);
        packet.fill_peer_manager_hdr(0, 0, 0);

        let compressor = DefaultCompressor {};

        // short text can't be compressed
        compressor
            .compress(&mut packet, CompressorAlgo::ZstdDefault)
            .await
            .unwrap();
        assert!(!packet.peer_manager_header().unwrap().is_compressed());

        compressor.decompress(&mut packet).await.unwrap();
        assert_eq!(packet.payload(), text);
        assert!(!packet.peer_manager_header().unwrap().is_compressed());
    }

    #[tokio::test]
    async fn adaptive_compressor_skips_high_entropy_tls_and_recovers_for_compressible_payloads() {
        use rand::{RngCore, SeedableRng};
        let adaptive = AdaptiveCompressor::new(true);
        let default_comp = DefaultCompressor::new();
        let mut rng = rand::rngs::StdRng::seed_from_u64(0x2026_1127);

        let mut skipped = 0usize;
        for _ in 0..20 {
            let mut raw = vec![0u8; 1024];
            rng.fill_bytes(&mut raw);
            let mut pkt = ZCPacket::new_with_payload(&raw);
            pkt.fill_peer_manager_hdr(1, 2, 0);
            let out = adaptive
                .compress_adaptive_for(2, 0, &mut pkt, CompressorAlgo::ZstdDefault)
                .await
                .unwrap();
            if out == AdaptiveCompressOutcome::SkippedAdaptive {
                skipped += 1;
            }
            assert!(!pkt.peer_manager_header().unwrap().is_compressed());
            default_comp.decompress(&mut pkt).await.unwrap();
            assert_eq!(pkt.payload(), raw.as_slice());
        }
        assert_eq!(skipped, 12);

        for _ in 0..52 {
            let mut pkt = ZCPacket::new_with_payload(&[0x5Au8; 256]);
            pkt.fill_peer_manager_hdr(1, 2, 0);
            let out = adaptive
                .compress_adaptive_for(2, 0, &mut pkt, CompressorAlgo::ZstdDefault)
                .await
                .unwrap();
            assert_eq!(out, AdaptiveCompressOutcome::SkippedAdaptive);
        }

        let compressible = vec![b'A'; 512];
        let mut pkt = ZCPacket::new_with_payload(&compressible);
        pkt.fill_peer_manager_hdr(1, 2, 0);
        let out = adaptive
            .compress_adaptive_for(2, 0, &mut pkt, CompressorAlgo::ZstdDefault)
            .await
            .unwrap();
        assert_eq!(out, AdaptiveCompressOutcome::Compressed);
        assert!(pkt.peer_manager_header().unwrap().is_compressed());
        default_comp.decompress(&mut pkt).await.unwrap();
        assert_eq!(pkt.payload(), compressible.as_slice());
    }

    #[tokio::test]
    async fn adaptive_compressor_isolates_peers_classes_concurrency_and_old_new_compat() {
        use rand::{RngCore, SeedableRng};
        let adaptive = Arc::new(AdaptiveCompressor::new(true));
        let legacy = DefaultCompressor::new();
        let mut rng = rand::rngs::StdRng::seed_from_u64(0x9988_7766);

        // Saturate peer 10 (class 1) with high-entropy TLS data so it enters skip mode.
        for _ in 0..12 {
            let mut raw = vec![0u8; 512];
            rng.fill_bytes(&mut raw);
            let mut pkt = ZCPacket::new_with_payload(&raw);
            pkt.fill_peer_manager_hdr(1, 10, 1);
            let _ = adaptive
                .compress_adaptive_for(10, 1, &mut pkt, CompressorAlgo::ZstdDefault)
                .await
                .unwrap();
        }

        // Peer 20 (same class) and Peer 10 (different traffic class 2) MUST still compress!
        let compressible = vec![b'Z'; 1024];
        let mut pkt_p20 = ZCPacket::new_with_payload(&compressible);
        pkt_p20.fill_peer_manager_hdr(1, 20, 1);
        assert_eq!(
            adaptive
                .compress_adaptive_for(20, 1, &mut pkt_p20, CompressorAlgo::ZstdDefault)
                .await
                .unwrap(),
            AdaptiveCompressOutcome::Compressed
        );
        legacy.decompress(&mut pkt_p20).await.unwrap();
        assert_eq!(pkt_p20.payload(), compressible.as_slice());

        let mut pkt_p10_c2 = ZCPacket::new_with_payload(&compressible);
        pkt_p10_c2.fill_peer_manager_hdr(1, 10, 2);
        assert_eq!(
            adaptive
                .compress_adaptive_for(10, 2, &mut pkt_p10_c2, CompressorAlgo::ZstdDefault)
                .await
                .unwrap(),
            AdaptiveCompressOutcome::Compressed
        );

        // Old-to-new compatibility: legacy DefaultCompressor output decompresses cleanly.
        let mut legacy_pkt = ZCPacket::new_with_payload(&compressible);
        legacy_pkt.fill_peer_manager_hdr(20, 1, 1);
        legacy
            .compress(&mut legacy_pkt, CompressorAlgo::ZstdDefault)
            .await
            .unwrap();
        assert!(legacy_pkt.peer_manager_header().unwrap().is_compressed());
        legacy.decompress(&mut legacy_pkt).await.unwrap();
        assert_eq!(legacy_pkt.payload(), compressible.as_slice());

        // Multi-threaded concurrent mixed traffic + bounded state table check.
        let mut handles = Vec::new();
        for tid in 0u32..8 {
            let comp = adaptive.clone();
            handles.push(tokio::spawn(async move {
                let mut trng = rand::rngs::StdRng::seed_from_u64(1000 + tid as u64);
                let decomp = DefaultCompressor::new();
                for seq in 0..40u32 {
                    let peer = 100 + tid * 4 + (seq % 4);
                    let raw = if tid % 2 == 0 {
                        let mut b = vec![0u8; 512];
                        trng.fill_bytes(&mut b);
                        b
                    } else {
                        vec![b'M'; 512]
                    };
                    let mut pkt = ZCPacket::new_with_payload(&raw);
                    pkt.fill_peer_manager_hdr(1, peer, 1);
                    let out = comp
                        .compress_adaptive_for(peer, 1, &mut pkt, CompressorAlgo::ZstdDefault)
                        .await
                        .unwrap();
                    if tid % 2 == 1 {
                        assert_eq!(out, AdaptiveCompressOutcome::Compressed);
                    }
                    decomp.decompress(&mut pkt).await.unwrap();
                    assert_eq!(pkt.payload(), raw.as_slice());
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert!(adaptive.tracked_stream_count() <= MAX_TRACKED_STREAMS);
    }
}
