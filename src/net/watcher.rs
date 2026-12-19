//! Debounced OS network change watcher
//!
//! Subscribes to Windows IP Helper notifications (`NotifyIpInterfaceChange`, `NotifyUnicastIpAddressChange`, `NotifyRouteChange2`),
//! coalescing short DHCP, Wi-Fi, and adapter bursts into a single generation bump

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

const COALESCE_WINDOW: Duration = Duration::from_millis(400);

pub struct CoalescedTrigger {
    dirty: AtomicBool,
    notify: Notify,
}

impl CoalescedTrigger {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            dirty: AtomicBool::new(false),
            notify: Notify::new(),
        })
    }

    pub fn trigger(&self) {
        if !self.dirty.swap(true, Ordering::AcqRel) {
            self.notify.notify_one();
        }
    }

    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }

    pub async fn wait_coalesced(&self, window: Duration) -> bool {
        self.notify.notified().await;
        tokio::time::sleep(window).await;
        self.take_dirty()
    }
}

pub struct DesktopNetworkWatcher {
    #[cfg(target_os = "windows")]
    _guards: Vec<win_watch::NotifyGuard>,
    epoch: Arc<AtomicU64>,
    task: JoinHandle<()>,
}

impl Drop for DesktopNetworkWatcher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl DesktopNetworkWatcher {
    pub fn start(on_change: Arc<dyn Fn(u64) + Send + Sync>) -> Self {
        let trigger = CoalescedTrigger::new();
        let epoch = Arc::new(AtomicU64::new(1));
        let epoch_bg = epoch.clone();

        #[cfg(target_os = "windows")]
        let guards = win_watch::register(trigger.clone());

        let task = crate::secure_room::runtime().spawn(async move {
            #[cfg(not(target_os = "windows"))]
            let mut prev = super::egress::enumerate_adapters()
                .into_iter()
                .map(|a| (a.name, a.is_up, a.ipv4s))
                .collect::<Vec<_>>();

            loop {
                #[cfg(target_os = "windows")]
                {
                    if trigger.wait_coalesced(COALESCE_WINDOW).await {
                        let next = epoch_bg.fetch_add(1, Ordering::AcqRel) + 1;
                        on_change(next);
                    }
                }
                #[cfg(not(target_os = "windows"))]
                {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    let cur = super::egress::enumerate_adapters()
                        .into_iter()
                        .map(|a| (a.name, a.is_up, a.ipv4s))
                        .collect::<Vec<_>>();
                    if cur != prev {
                        prev = cur;
                        tokio::time::sleep(COALESCE_WINDOW).await;
                        let next = epoch_bg.fetch_add(1, Ordering::AcqRel) + 1;
                        on_change(next);
                    }
                }
            }
        });

        Self {
            #[cfg(target_os = "windows")]
            _guards: guards,
            epoch,
            task,
        }
    }

    pub fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
}

#[cfg(target_os = "windows")]
mod win_watch {
    use super::CoalescedTrigger;
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::Arc;

    const AF_UNSPEC: u16 = 0;
    const NO_ERROR: u32 = 0;

    type NotifyCb = unsafe extern "system" fn(*const c_void, *const c_void, u32);

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn NotifyIpInterfaceChange(
            family: u16,
            callback: NotifyCb,
            caller_context: *const c_void,
            initial_notification: u8,
            notification_handle: *mut *mut c_void,
        ) -> u32;
        fn NotifyUnicastIpAddressChange(
            family: u16,
            callback: NotifyCb,
            caller_context: *const c_void,
            initial_notification: u8,
            notification_handle: *mut *mut c_void,
        ) -> u32;
        fn NotifyRouteChange2(
            family: u16,
            callback: NotifyCb,
            caller_context: *const c_void,
            initial_notification: u8,
            notification_handle: *mut *mut c_void,
        ) -> u32;
        fn CancelMibChangeNotify2(notification_handle: *mut c_void) -> u32;
    }

    pub(super) struct NotifyGuard {
        handle: *mut c_void,
        ctx_ptr: *const CoalescedTrigger,
    }

    unsafe impl Send for NotifyGuard {}
    unsafe impl Sync for NotifyGuard {}

    impl Drop for NotifyGuard {
        fn drop(&mut self) {
            unsafe {
                if !self.handle.is_null() {
                    let _ = CancelMibChangeNotify2(self.handle);
                    self.handle = null_mut();
                }
                if !self.ctx_ptr.is_null() {
                    let _ = Arc::from_raw(self.ctx_ptr);
                    self.ctx_ptr = null_mut();
                }
            }
        }
    }

    unsafe extern "system" fn on_change(
        caller_ctx: *const c_void,
        _row: *const c_void,
        _notification_type: u32,
    ) {
        if !caller_ctx.is_null() {
            let trig = unsafe { &*(caller_ctx as *const CoalescedTrigger) };
            trig.trigger();
        }
    }

    pub(super) fn register(trigger: Arc<CoalescedTrigger>) -> Vec<NotifyGuard> {
        let mut guards = Vec::new();
        for reg_fn in [
            NotifyIpInterfaceChange as unsafe extern "system" fn(u16, NotifyCb, *const c_void, u8, *mut *mut c_void) -> u32,
            NotifyUnicastIpAddressChange,
            NotifyRouteChange2,
        ] {
            let mut handle: *mut c_void = null_mut();
            let raw = Arc::into_raw(trigger.clone());
            let rc = unsafe { reg_fn(AF_UNSPEC, on_change, raw as *const c_void, 0, &mut handle) };
            if rc == NO_ERROR && !handle.is_null() {
                guards.push(NotifyGuard { handle, ctx_ptr: raw });
            } else {
                unsafe {
                    let _ = Arc::from_raw(raw);
                }
            }
        }
        guards
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn coalesces_rapid_dhcp_burst_into_single_notification() {
        let trig = CoalescedTrigger::new();
        let t2 = trig.clone();
        let waiter = tokio::spawn(async move {
            t2.wait_coalesced(Duration::from_millis(60)).await
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        for _ in 0..15 {
            trig.trigger();
        }
        assert!(waiter.await.unwrap());
        assert!(!trig.take_dirty());
    }
}
