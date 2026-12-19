use std::time::Instant;

pub const INITIAL_RATE: f64 = 0.25;
const MIB: f64 = 1_048_576.0;

#[derive(Clone, Copy, Debug)]
pub struct Sample {
    at: Instant,
    cpu: Option<(u64, u64)>,
    free_memory: Option<u64>,
    upload: Option<(u32, u64, u64)>,
}

impl Sample {
    pub fn collect() -> Self {
        let (cpu, free_memory, upload) = system_sample();
        Self {
            at: Instant::now(),
            cpu,
            free_memory,
            upload,
        }
    }

    pub fn rate(
        self,
        previous: Option<Self>,
        hosting: bool,
        players: usize,
        link_busy: bool,
    ) -> f64 {
        let mut budget: f64 = if hosting { 0.625 } else { 1.25 };
        if players >= 5 {
            budget *= 0.65;
        }
        if link_busy {
            budget *= 0.36;
        }
        if std::thread::available_parallelism().map_or(1, usize::from) <= 4 {
            budget *= 0.75;
        }
        match self.free_memory {
            Some(bytes) if bytes < 1_500_000_000 => budget *= 0.38,
            Some(bytes) if bytes < 3_000_000_000 => budget *= 0.70,
            None => budget = budget.min(INITIAL_RATE),
            _ => {}
        }

        if let Some((old_idle, old_total)) = previous.and_then(|sample| sample.cpu)
            && let Some((idle, total)) = self.cpu
            && total > old_total
        {
            let load = 1.0 - idle.saturating_sub(old_idle) as f64 / (total - old_total) as f64;
            if load > 0.8 {
                budget *= 0.30;
            } else if load > 0.6 {
                budget *= 0.58;
            }
        }
        if let Some((index, octets, link_bits)) = self.upload {
            let physical_mib_s = link_bits as f64 / (8.0 * MIB);
            // Use LAN link speed only as an upper cap, never as real WAN upload bandwidth
            let estimated_mib_s = (physical_mib_s * 0.15).min(4.0);
            budget = budget.min(estimated_mib_s * 0.35);
            if let Some(old) = previous
                && let Some((old_index, old_octets, _)) = old.upload
                && index == old_index
            {
                let elapsed = self
                    .at
                    .saturating_duration_since(old.at)
                    .as_secs_f64()
                    .max(1.0);
                let active = octets.saturating_sub(old_octets) as f64 / elapsed / MIB;
                budget = budget.min((estimated_mib_s - active).max(0.0) * 0.30);
            }
        } else {
            budget = budget.min(INITIAL_RATE);
        }
        ((budget * 8.0).floor() / 8.0).clamp(0.125, 1.25)
    }
}

#[cfg(windows)]
fn system_sample() -> (Option<(u64, u64)>, Option<u64>, Option<(u32, u64, u64)>) {
    use winapi::shared::minwindef::FILETIME;
    use winapi::shared::netioapi::{GetIfEntry2, MIB_IF_ROW2};
    use winapi::um::processthreadsapi::GetSystemTimes;
    use winapi::um::sysinfoapi::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let time =
        |value: FILETIME| (u64::from(value.dwHighDateTime) << 32) | u64::from(value.dwLowDateTime);
    let (mut idle, mut kernel, mut user) = unsafe { std::mem::zeroed() };
    let cpu = (unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0)
        .then(|| (time(idle), time(kernel) + time(user)));

    let mut memory: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    memory.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    let free_memory =
        (unsafe { GlobalMemoryStatusEx(&mut memory) } != 0).then_some(memory.ullAvailPhys);

    let index = {
        let state = crate::net::network_state().lock();
        let selected = state
            .selection
            .as_ref()
            .and_then(|selection| selection.active_interface.as_deref());
        state
            .adapters
            .iter()
            .find(|adapter| adapter.is_up && Some(adapter.name.as_str()) == selected)
            .or_else(|| {
                state
                    .adapters
                    .iter()
                    .filter(|adapter| adapter.is_up && adapter.has_default_route)
                    .min_by_key(|adapter| adapter.metric)
            })
            .map(|adapter| adapter.index)
    };
    let interface = index.and_then(|index| {
        let mut row: MIB_IF_ROW2 = unsafe { std::mem::zeroed() };
        row.InterfaceIndex = index;
        (unsafe { GetIfEntry2(&mut row) } == 0 && row.TransmitLinkSpeed > 0).then_some((
            index,
            row.OutOctets,
            row.TransmitLinkSpeed,
        ))
    });
    (cpu, free_memory, interface)
}

#[cfg(not(windows))]
fn system_sample() -> (Option<(u64, u64)>, Option<u64>, Option<(u32, u64, u64)>) {
    (None, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn relay_budget_gives_priority_to_busy_hosts_and_unknown_links() {
        let now = Instant::now();
        let idle = Sample {
            at: now,
            cpu: Some((100, 100)),
            free_memory: Some(4_000_000_000),
            upload: Some((4, 0, 100_000_000)),
        };
        let active = Sample {
            at: now + Duration::from_secs(2),
            cpu: Some((104, 200)),
            upload: Some((4, 12_000_000, 100_000_000)),
            ..idle
        };
        assert!(idle.rate(None, false, 2, false) > active.rate(Some(idle), true, 8, true));
        assert_eq!(active.rate(Some(idle), true, 8, true), 0.125);
        let unknown = Sample {
            upload: None,
            ..idle
        };
        assert!(unknown.rate(None, false, 2, false) <= INITIAL_RATE);
    }
}
