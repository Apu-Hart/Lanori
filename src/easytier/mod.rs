use crate::controller::ConnectionDifficulty;
use crate::easytier::argument::{Argument, PortForward};
use cfg_if::cfg_if;
use std::cmp::PartialEq;
use std::net::Ipv4Addr;

pub mod argument;
pub mod publics;

cfg_if! {
    if #[cfg(not(target_os = "android"))] {
        mod executable_impl;
        use executable_impl as inner;

        pub use inner::{
            initialize, cleanup, sha256_bytes_pub, RelayPreferences, RelayRpcOutcome,
            RelaySyncState, RoomRelayAuth, NetworkTelemetry, LiveQueryError,
            get_relay_preferences, validate_rate_mib_s, update_relay_rate_preference_checked,
            apply_relay_policy_rpc, apply_relay_policy_rpc_detailed, apply_egress_policy_rpc,
            query_relay_status_live_strict, reset_e2e_trust_rpc, query_e2e_status_live_strict,
            parse_core_relay_state, rate_matches, RelayObservation,
        };
    } else {
        mod linkage_impl;
        use linkage_impl as inner;

        pub use inner::EasyTierTunRequest;
    }
}

pub struct EasyTier(inner::EasyTier);

#[cfg(all(test, target_os = "windows"))]
pub(crate) fn test_relay_session(network: &str) -> (
    EasyTier,
    std::sync::Arc<parking_lot::Mutex<std::process::Child>>,
) {
    let (session, child) = inner::test_relay_session(network);
    (EasyTier(session), child)
}

#[derive(Debug)]
pub struct EasyTierMember {
    pub hostname: String,
    pub address: Option<Ipv4Addr>,
    pub is_local: bool,
    pub nat: NatType,
}

#[derive(Clone, Debug, PartialEq)]
pub enum NatType {
    Unknown,
    OpenInternet,
    NoPAT,
    FullCone,
    Restricted,
    PortRestricted,
    Symmetric,
    SymmetricUdpWall,
    SymmetricEasyIncrease,
    SymmetricEasyDecrease,
}

pub fn calc_conn_difficulty(left: &NatType, right: &NatType) -> ConnectionDifficulty {
    let is = |types: &[NatType]| -> bool {
        types.contains(left) || types.contains(right)
    };

    if is(&[NatType::OpenInternet]) {
        ConnectionDifficulty::Easiest
    } else if is(&[NatType::NoPAT,NatType::FullCone]) {
        ConnectionDifficulty::Simple
    } else if is(&[NatType::Restricted, NatType::PortRestricted]) {
        ConnectionDifficulty::Medium
    } else {
        ConnectionDifficulty::Tough
    }
}

pub fn create(args: Vec<Argument>) -> EasyTier {
    EasyTier(inner::create(args))
}

impl EasyTier {
    pub fn is_alive(&self) -> bool {
        self.0.is_alive()
    }

    pub fn get_players(&self) -> Option<Vec<EasyTierMember>> {
        self.0.get_players()
    }

    pub fn add_port_forward(&mut self, forwards: &[PortForward]) -> bool {
        self.0.add_port_forward(forwards)
    }

    #[cfg(not(target_os = "android"))]
    pub fn telemetry_handle(&self) -> std::sync::Arc<parking_lot::Mutex<NetworkTelemetry>> {
        self.0.telemetry_handle()
    }

    #[cfg(not(target_os = "android"))]
    pub fn relay_auth_handle(&self) -> std::sync::Arc<parking_lot::Mutex<RoomRelayAuth>> {
        self.0.relay_auth_handle()
    }

    #[cfg(not(target_os = "android"))]
    pub fn relay_policy_coord_handle(&self) -> std::sync::Arc<parking_lot::Mutex<()>> {
        self.0.relay_policy_coord_handle()
    }

    #[cfg(not(target_os = "android"))]
    pub fn session_seq(&self) -> u64 {
        self.0.session_seq()
    }

    #[cfg(not(target_os = "android"))]
    pub fn session_alive_handle(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.0.session_alive_handle()
    }

    #[cfg(not(target_os = "android"))]
    pub fn room_id(&self) -> String {
        self.0.room_id()
    }

    #[cfg(not(target_os = "android"))]
    pub fn rpc_endpoint(&self) -> (std::path::PathBuf, u16, String) {
        self.0.rpc_endpoint()
    }
}
