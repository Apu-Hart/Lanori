//! Desktop network management layer:
//! - `egress`: multi-NIC egress selection (`Auto` / `FollowSystem` / `SpecificInterface`)
//! - `port_map`: opt-in UPnP IGD / NAT-PMP (RFC 6886) / PCP (RFC 6887) port mapping
//! - `watcher`: debounced OS network change watcher

pub mod egress;
pub mod port_map;
pub mod watcher;

use egress::{EgressPolicy, EgressSelection, NetworkAdapterInfo, SwitchHysteresis};
use parking_lot::Mutex;
use port_map::MappingStage;
use std::sync::OnceLock;
use std::time::Instant;

#[derive(Clone, Debug)]
pub struct DesktopNetworkState {
    pub policy: EgressPolicy,
    pub policy_generation: u64,
    pub selection: Option<EgressSelection>,
    pub adapters: Vec<NetworkAdapterInfo>,
    pub hysteresis: SwitchHysteresis,
    pub port_map_authorized: bool,
    pub port_map_auth_rev: u64,
    pub port_map_stage: MappingStage,
    pub network_epoch: u64,
    pub last_error: Option<String>,
    pub forbidden_game_ports: Vec<u16>,
}

impl Default for DesktopNetworkState {
    fn default() -> Self {
        Self {
            policy: EgressPolicy::Auto,
            policy_generation: 1,
            selection: None,
            adapters: Vec::new(),
            hysteresis: SwitchHysteresis::default(),
            port_map_authorized: false,
            port_map_auth_rev: 1,
            port_map_stage: MappingStage::Idle,
            network_epoch: 1,
            last_error: None,
            forbidden_game_ports: Vec::new(),
        }
    }
}

impl DesktopNetworkState {
    pub fn egress_status_label(&self) -> String {
        if let Some(err) = &self.last_error {
            return format!("出口异常: {err}");
        }
        if let Some(sel) = &self.selection {
            return sel.active_friendly_name.clone();
        }
        self.policy.display_label()
    }

    pub fn port_map_status_label(&self) -> String {
        if !self.port_map_authorized {
            return "已关闭".to_string();
        }
        self.port_map_stage.short_label().to_string()
    }
}

static NET_STATE: OnceLock<Mutex<DesktopNetworkState>> = OnceLock::new();
static EGRESS_RPC_SERIALIZER: OnceLock<Mutex<()>> = OnceLock::new();

pub fn network_state() -> &'static Mutex<DesktopNetworkState> {
    NET_STATE.get_or_init(|| Mutex::new(DesktopNetworkState::default()))
}

fn egress_rpc_lock() -> &'static Mutex<()> {
    EGRESS_RPC_SERIALIZER.get_or_init(|| Mutex::new(()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EgressApplyStatus {
    Applied(EgressSelection),
    Superseded,
    Error(String),
}

/// Reserve a monotonic policy generation synchronously so overlapping probes and RPCs stay ordered
pub fn begin_egress_policy_update(policy: EgressPolicy) -> u64 {
    let mut guard = network_state().lock();
    guard.policy = policy;
    guard.policy_generation = guard.policy_generation.saturating_add(1);
    guard.policy_generation
}

pub fn current_policy_generation() -> u64 {
    network_state().lock().policy_generation
}

/// Evaluate and commit a user policy change for `generation`, returning `Superseded` if a newer one arrived
pub fn evaluate_egress_policy_for_generation(
    generation: u64,
    policy: EgressPolicy,
) -> EgressApplyStatus {
    if current_policy_generation() != generation {
        return EgressApplyStatus::Superseded;
    }
    let mut adapters = egress::enumerate_adapters();
    egress::probe_adapters_quality(&mut adapters);
    commit_egress_evaluation_status(generation, policy, adapters, false)
}

/// Serialize live EasyTier egress RPCs and skip superseded requests so slow tasks cannot overwrite newer bindings
pub fn apply_egress_rpc_if_current<F>(
    expected_generation: u64,
    bind_interface: Option<&str>,
    apply_rpc: F,
) -> Result<Option<String>, String>
where
    F: FnOnce(Option<&str>) -> Result<Option<String>, String>,
{
    let _serial = egress_rpc_lock().lock();
    if current_policy_generation() != expected_generation {
        return Ok(None);
    }
    apply_rpc(bind_interface)
}

/// Apply a user egress policy change off the UI thread and advance `policy_generation` to block stale watcher writes
pub fn set_egress_policy(policy: EgressPolicy) -> Result<EgressSelection, String> {
    let generation = begin_egress_policy_update(policy.clone());
    match evaluate_egress_policy_for_generation(generation, policy) {
        EgressApplyStatus::Applied(sel) => Ok(sel),
        EgressApplyStatus::Superseded => snapshot()
            .selection
            .ok_or_else(|| "网络出口策略已被更新请求取代".to_string()),
        EgressApplyStatus::Error(err) => Err(err),
    }
}

/// Handle OS network changes in the background using the live shared policy (not a startup capture),
/// probe gateway reachability, persist hysteresis state, and return `(generation, status)` for generation-checked RPC
pub fn on_os_network_changed_versioned(epoch: u64) -> (u64, EgressApplyStatus) {
    let (generation, current_policy) = {
        let mut guard = network_state().lock();
        guard.network_epoch = epoch.max(guard.network_epoch.saturating_add(1));
        (guard.policy_generation, guard.policy.clone())
    };
    let mut adapters = egress::enumerate_adapters();
    egress::probe_adapters_quality(&mut adapters);
    let status = commit_egress_evaluation_status(generation, current_policy, adapters, true);
    (generation, status)
}

pub fn on_os_network_changed(epoch: u64) -> Result<EgressSelection, String> {
    match on_os_network_changed_versioned(epoch).1 {
        EgressApplyStatus::Applied(sel) => Ok(sel),
        EgressApplyStatus::Superseded => snapshot()
            .selection
            .ok_or_else(|| "过期的网络探测结果已丢弃".to_string()),
        EgressApplyStatus::Error(err) => Err(err),
    }
}

pub fn commit_egress_evaluation_status(
    expected_generation: u64,
    policy: EgressPolicy,
    adapters: Vec<NetworkAdapterInfo>,
    apply_hysteresis: bool,
) -> EgressApplyStatus {
    let mut guard = network_state().lock();
    if guard.policy_generation != expected_generation {
        return EgressApplyStatus::Superseded;
    }
    let prev_iface = guard
        .selection
        .as_ref()
        .and_then(|s| s.active_interface.clone());
    let hyst_ref = if apply_hysteresis && matches!(policy, EgressPolicy::Auto) {
        Some(&guard.hysteresis)
    } else {
        None
    };
    let result = egress::select_egress(&policy, &adapters, prev_iface.as_deref(), hyst_ref);
    guard.adapters = adapters;
    match result {
        Ok(sel) => {
            if prev_iface.is_some() && prev_iface != sel.active_interface {
                guard.hysteresis.last_switch_at = Instant::now();
            } else if prev_iface.is_none() && sel.active_interface.is_some() && !apply_hysteresis {
                guard.hysteresis.last_switch_at = Instant::now();
            }
            guard.selection = Some(sel.clone());
            guard.last_error = None;
            EgressApplyStatus::Applied(sel)
        }
        Err(err) => {
            guard.selection = None;
            guard.last_error = Some(err.clone());
            EgressApplyStatus::Error(err)
        }
    }
}

/// Core state commit helper, rejects stale `expected_generation`
pub fn commit_egress_evaluation(
    expected_generation: u64,
    policy: EgressPolicy,
    adapters: Vec<NetworkAdapterInfo>,
    apply_hysteresis: bool,
) -> Result<EgressSelection, String> {
    match commit_egress_evaluation_status(expected_generation, policy, adapters, apply_hysteresis) {
        EgressApplyStatus::Applied(sel) => Ok(sel),
        EgressApplyStatus::Superseded => snapshot()
            .selection
            .ok_or_else(|| "过期的网络探测结果已丢弃".to_string()),
        EgressApplyStatus::Error(err) => Err(err),
    }
}

pub fn set_port_map_authorization(authorized: bool) -> u64 {
    let mut guard = network_state().lock();
    guard.port_map_authorized = authorized;
    guard.port_map_auth_rev = guard.port_map_auth_rev.saturating_add(1);
    if !authorized {
        guard.port_map_stage = MappingStage::Idle;
    }
    guard.port_map_auth_rev
}

pub fn update_port_map_stage(stage: MappingStage) {
    network_state().lock().port_map_stage = stage;
}

pub fn update_port_map_stage_if_auth_rev(expected_rev: u64, stage: MappingStage) -> bool {
    let mut guard = network_state().lock();
    if guard.port_map_auth_rev != expected_rev || !guard.port_map_authorized {
        return false;
    }
    guard.port_map_stage = stage;
    true
}

pub fn set_forbidden_game_ports(ports: Vec<u16>) {
    network_state().lock().forbidden_game_ports = ports;
}

pub fn snapshot() -> DesktopNetworkState {
    network_state().lock().clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use egress::{InterfaceKind, InterfaceQuality};
    use std::net::Ipv4Addr;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    // Serialize access to global `NET_STATE` across parallel unit tests
    static TEST_LOCK: StdMutex<()> = StdMutex::new(());

    fn mk_adapter(name: &str, kind: InterfaceKind, ip: Ipv4Addr, gw: Ipv4Addr, metric: u32) -> NetworkAdapterInfo {
        NetworkAdapterInfo {
            name: name.into(),
            friendly_name: name.into(),
            index: metric,
            kind,
            is_up: true,
            has_default_route: true,
            ipv4s: vec![ip],
            ipv6s: Vec::new(),
            gateway_ipv4: Some(gw),
            metric,
            quality: InterfaceQuality {
                gateway_probed: true,
                gateway_reachable: true,
                rtt_ms: Some(2.0),
                jitter_ms: Some(0.2),
                loss_pct: Some(0.0),
                ..Default::default()
            },
        }
    }

    #[test]
    fn network_change_never_overwrites_updated_user_policy_and_discards_stale_probe() {
        let _guard = TEST_LOCK.lock().unwrap();
        let eth = mk_adapter("Ethernet", InterfaceKind::Ethernet, Ipv4Addr::new(192, 168, 1, 10), Ipv4Addr::new(192, 168, 1, 1), 10);
        let wifi = mk_adapter("WLAN", InterfaceKind::Wifi, Ipv4Addr::new(192, 168, 1, 20), Ipv4Addr::new(192, 168, 1, 1), 20);

        // Start in `Auto` policy
        let gen1 = {
            let mut st = network_state().lock();
            *st = DesktopNetworkState::default();
            st.policy = EgressPolicy::Auto;
            st.policy_generation
        };
        let sel1 = commit_egress_evaluation(gen1, EgressPolicy::Auto, vec![eth.clone(), wifi.clone()], false).unwrap();
        assert_eq!(sel1.bind_interface_arg.as_deref(), Some("Ethernet"));

        // Switching to `FollowSystem` increments policy generation
        let gen2 = {
            let mut st = network_state().lock();
            st.policy = EgressPolicy::FollowSystem;
            st.policy_generation += 1;
            st.policy_generation
        };
        let sel2 = commit_egress_evaluation(gen2, EgressPolicy::FollowSystem, vec![eth.clone(), wifi.clone()], false).unwrap();
        assert_eq!(sel2.policy, EgressPolicy::FollowSystem);
        assert_eq!(sel2.bind_interface_arg, None);

        // Drop stale gen1 probe results so they cannot overwrite newer state
        let _ = commit_egress_evaluation(gen1, EgressPolicy::Auto, vec![eth.clone(), wifi.clone()], true);
        let snap = snapshot();
        assert_eq!(snap.policy, EgressPolicy::FollowSystem);
        assert_eq!(snap.selection.unwrap().bind_interface_arg, None);

        // Subsequent network events must read the live policy (`FollowSystem`), not startup `Auto`
        let (live_gen, live_policy) = {
            let mut st = network_state().lock();
            st.network_epoch += 1;
            (st.policy_generation, st.policy.clone())
        };
        assert_eq!(live_policy, EgressPolicy::FollowSystem);
        let sel3 = commit_egress_evaluation(live_gen, live_policy, vec![eth, wifi], true).unwrap();
        assert_eq!(sel3.policy, EgressPolicy::FollowSystem);
        assert_eq!(sel3.bind_interface_arg, None);
    }

    #[test]
    fn hysteresis_cooldown_persists_real_last_switch_timestamp() {
        let _guard = TEST_LOCK.lock().unwrap();
        let eth = mk_adapter("Ethernet", InterfaceKind::Ethernet, Ipv4Addr::new(192, 168, 1, 10), Ipv4Addr::new(192, 168, 1, 1), 10);
        let wifi = mk_adapter("WLAN", InterfaceKind::Wifi, Ipv4Addr::new(192, 168, 1, 20), Ipv4Addr::new(192, 168, 1, 1), 20);

        let generation = {
            let mut st = network_state().lock();
            *st = DesktopNetworkState::default();
            st.policy = EgressPolicy::Auto;
            st.hysteresis.last_switch_at = Instant::now() - Duration::from_secs(60);
            st.policy_generation
        };
        // Initially only Wi-Fi is available
        let s1 = commit_egress_evaluation(generation, EgressPolicy::Auto, vec![wifi.clone()], true).unwrap();
        assert_eq!(s1.active_interface.as_deref(), Some("WLAN"));

        // Switch to Ethernet once wired link is up, past 15s cooldown, and score margin passes
        let s2 = commit_egress_evaluation(generation, EgressPolicy::Auto, vec![wifi.clone(), eth.clone()], true).unwrap();
        assert_eq!(s2.active_interface.as_deref(), Some("Ethernet"));
        assert!(snapshot().hysteresis.last_switch_at.elapsed() < Duration::from_secs(5));

        // Ignore brief Ethernet jitter within the 15s cooldown to prevent flapping
        let mut degraded_eth = eth;
        degraded_eth.quality.rtt_ms = Some(150.0);
        let s3 = commit_egress_evaluation(generation, EgressPolicy::Auto, vec![wifi, degraded_eth], true).unwrap();
        assert_eq!(s3.active_interface.as_deref(), Some("Ethernet"));
    }

    #[test]
    fn out_of_order_async_egress_updates_never_submit_stale_rpc() {
        let _guard = TEST_LOCK.lock().unwrap();
        *network_state().lock() = DesktopNetworkState::default();

        let gen_old = begin_egress_policy_update(EgressPolicy::SpecificInterface("Ethernet".into()));
        let gen_new = begin_egress_policy_update(EgressPolicy::FollowSystem);
        assert!(gen_new > gen_old);

        let submitted = std::sync::Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        // Newer task finishes first and commits `FollowSystem` (`None`)
        let sub_new = submitted.clone();
        let res_new = apply_egress_rpc_if_current(gen_new, None, |iface| {
            sub_new.lock().push(iface.map(str::to_string));
            Ok(Some("系统默认".into()))
        });
        assert!(res_new.unwrap().is_some());

        // Stale task arrives late with "Ethernet" and must be skipped
        let sub_old = submitted.clone();
        let res_old = apply_egress_rpc_if_current(gen_old, Some("Ethernet"), |iface| {
            sub_old.lock().push(iface.map(str::to_string));
            Ok(Some("Ethernet".into()))
        });
        assert!(res_old.unwrap().is_none());
        assert_eq!(*submitted.lock(), vec![None]);
    }
}
