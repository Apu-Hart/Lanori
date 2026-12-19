//! OS network-change watcher with burst coalescing.
//!
//! On Windows, subscribes to IP Helper change notifications (`NotifyIpInterfaceChange`,
//! `NotifyUnicastIpAddressChange`, `NotifyRouteChange2`) and coalesces rapid DHCP /
//! adapter-flap bursts into a single `GlobalCtx::bump_network_epoch` signal.
//! On non-Windows platforms, polls local interface snapshots cleanly without requiring
//! elevated privileges.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::common::global_ctx::ArcGlobalCtx;

const COALESCE_WINDOW: Duration = Duration::from_millis(400);

struct CoalesceSignal {
    dirty: AtomicBool,
    notify: Notify,
}

impl CoalesceSignal {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dirty: AtomicBool::new(false),
            notify: Notify::new(),
        })
    }

    fn trigger(&self) {
        if !self.dirty.swap(true, Ordering::AcqRel) {
            self.notify.notify_one();
        }
    }

    fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }
}

pub struct NetworkChangeMonitor {
    #[cfg(target_os = "windows")]
    _win_handles: Vec<win_impl::NotifyGuard>,
    task: JoinHandle<()>,
}

impl Drop for NetworkChangeMonitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl NetworkChangeMonitor {
    pub fn start(global_ctx: ArcGlobalCtx) -> Self {
        let signal = CoalesceSignal::new();

        #[cfg(target_os = "windows")]
        let win_handles = win_impl::register_notifications(signal.clone());

        let task = tokio::spawn(async move {
            #[cfg(not(target_os = "windows"))]
            let mut last_snapshot = snapshot_local_ips();

            loop {
                #[cfg(target_os = "windows")]
                {
                    signal.notify.notified().await;
                    // Coalesce burst notifications (DHCP lease churn, dual-stack add/remove).
                    tokio::time::sleep(COALESCE_WINDOW).await;
                    if signal.take_dirty() {
                        let epoch = global_ctx.bump_network_epoch("os_ip_helper_change");
                        tracing::info!(epoch, "coalesced OS network change; bumped network epoch");
                    }
                }

                #[cfg(not(target_os = "windows"))]
                {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    let current = snapshot_local_ips();
                    if current != last_snapshot {
                        last_snapshot = current;
                        tokio::time::sleep(COALESCE_WINDOW).await;
                        let epoch = global_ctx.bump_network_epoch("interface_snapshot_change");
                        tracing::info!(epoch, "detected interface snapshot change; bumped network epoch");
                    }
                }
            }
        });

        Self {
            #[cfg(target_os = "windows")]
            _win_handles: win_handles,
            task,
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn snapshot_local_ips() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(ifaces) = network_interface::NetworkInterface::show() {
        for iface in ifaces {
            for addr in iface.addr {
                out.push(format!("{}:{}", iface.name, addr.ip()));
            }
        }
    }
    out.sort();
    out
}

#[cfg(target_os = "windows")]
mod win_impl {
    use super::CoalesceSignal;
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::Arc;
    use windows_sys::Win32::Foundation::{HANDLE, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        CancelMibChangeNotify2, NotifyIpInterfaceChange, NotifyRouteChange2,
        NotifyUnicastIpAddressChange, MIB_IPINTERFACE_ROW, MIB_IPFORWARD_ROW2,
        MIB_NOTIFICATION_TYPE, MIB_UNICASTIPADDRESS_ROW,
    };
    use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;

    pub(super) struct NotifyGuard {
        handle: HANDLE,
        ctx_ptr: *const CoalesceSignal,
    }

    // HANDLE and raw Arc pointer are exclusively owned and cancelled in Drop.
    unsafe impl Send for NotifyGuard {}
    unsafe impl Sync for NotifyGuard {}

    impl Drop for NotifyGuard {
        fn drop(&mut self) {
            unsafe {
                if self.handle != 0 {
                    let _ = CancelMibChangeNotify2(self.handle);
                    self.handle = 0;
                }
                if !self.ctx_ptr.is_null() {
                    let _ = Arc::from_raw(self.ctx_ptr);
                    self.ctx_ptr = null_mut();
                }
            }
        }
    }

    unsafe extern "system" fn on_iface_change(
        caller_ctx: *const c_void,
        _row: *const MIB_IPINTERFACE_ROW,
        _notification_type: MIB_NOTIFICATION_TYPE,
    ) {
        if !caller_ctx.is_null() {
            let sig = &*(caller_ctx as *const CoalesceSignal);
            sig.trigger();
        }
    }

    unsafe extern "system" fn on_addr_change(
        caller_ctx: *const c_void,
        _row: *const MIB_UNICASTIPADDRESS_ROW,
        _notification_type: MIB_NOTIFICATION_TYPE,
    ) {
        if !caller_ctx.is_null() {
            let sig = &*(caller_ctx as *const CoalesceSignal);
            sig.trigger();
        }
    }

    unsafe extern "system" fn on_route_change(
        caller_ctx: *const c_void,
        _row: *const MIB_IPFORWARD_ROW2,
        _notification_type: MIB_NOTIFICATION_TYPE,
    ) {
        if !caller_ctx.is_null() {
            let sig = &*(caller_ctx as *const CoalesceSignal);
            sig.trigger();
        }
    }

    pub(super) fn register_notifications(signal: Arc<CoalesceSignal>) -> Vec<NotifyGuard> {
        let mut guards = Vec::new();

        unsafe {
            let mut handle: HANDLE = 0;
            let raw = Arc::into_raw(signal.clone());
            let rc = NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(on_iface_change),
                raw as *const c_void,
                0,
                &mut handle,
            );
            if rc == NO_ERROR && handle != 0 {
                guards.push(NotifyGuard {
                    handle,
                    ctx_ptr: raw,
                });
            } else {
                let _ = Arc::from_raw(raw);
            }

            let mut handle2: HANDLE = 0;
            let raw2 = Arc::into_raw(signal.clone());
            let rc2 = NotifyUnicastIpAddressChange(
                AF_UNSPEC,
                Some(on_addr_change),
                raw2 as *const c_void,
                0,
                &mut handle2,
            );
            if rc2 == NO_ERROR && handle2 != 0 {
                guards.push(NotifyGuard {
                    handle: handle2,
                    ctx_ptr: raw2,
                });
            } else {
                let _ = Arc::from_raw(raw2);
            }

            let mut handle3: HANDLE = 0;
            let raw3 = Arc::into_raw(signal);
            let rc3 = NotifyRouteChange2(
                AF_UNSPEC,
                Some(on_route_change),
                raw3 as *const c_void,
                0,
                &mut handle3,
            );
            if rc3 == NO_ERROR && handle3 != 0 {
                guards.push(NotifyGuard {
                    handle: handle3,
                    ctx_ptr: raw3,
                });
            } else {
                let _ = Arc::from_raw(raw3);
            }
        }

        guards
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn coalesces_burst_network_events_into_single_epoch_bump() {
        let sig = CoalesceSignal::new();
        for _ in 0..12 {
            sig.trigger();
        }
        assert!(sig.take_dirty());
        // Second drain without a new trigger must observe clean state.
        assert!(!sig.take_dirty());
    }
}
