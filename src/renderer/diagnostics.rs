//! Runtime renderer backend detection and opt-in perf telemetry
//!
//! Distinguishes hardware WGPU, software WGPU (WARP / llvmpipe), and Tiny-Skia fallback,
//! never reports GPU acceleration before confirming a hardware adapter at runtime

use serde_json::json;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenderBackendStatus {
    WgpuHardware {
        adapter: String,
        backend: String,
        device_type: String,
        driver: String,
    },
    WgpuSoftware {
        adapter: String,
        backend: String,
        driver: String,
    },
    TinySkiaFallback {
        reason: String,
    },
}

impl RenderBackendStatus {
    pub fn is_hardware_gpu(&self) -> bool {
        matches!(self, Self::WgpuHardware { .. })
    }

    pub fn summary(&self) -> String {
        match self {
            Self::WgpuHardware {
                adapter,
                backend,
                device_type,
                driver,
            } => format!(
                "WGPU-Hardware (adapter={adapter}, api={backend}, type={device_type}, driver={driver})"
            ),
            Self::WgpuSoftware {
                adapter,
                backend,
                driver,
            } => format!(
                "WGPU-SoftwareAdapter (adapter={adapter}, api={backend}, driver={driver})"
            ),
            Self::TinySkiaFallback { reason } => {
                format!("Tiny-Skia-CPU-Fallback (reason={reason})")
            }
        }
    }
}

/// Read the initialized backend info reported by vendored `iced_wgpu`
pub fn detect_render_backend() -> RenderBackendStatus {
    if let Some(info) = iced_wgpu::gpu_runtime_info() {
        if info.is_software_adapter {
            return RenderBackendStatus::WgpuSoftware {
                adapter: info.adapter_name.clone(),
                backend: info.backend.clone(),
                driver: info.driver_info.clone(),
            };
        }
        return RenderBackendStatus::WgpuHardware {
            adapter: info.adapter_name.clone(),
            backend: info.backend.clone(),
            device_type: info.device_type.clone(),
            driver: info.driver_info.clone(),
        };
    }

    let forced_env = std::env::var("ICED_BACKEND").ok();
    let reason = if let Some(err) = iced_wgpu::gpu_init_error() {
        err.to_string()
    } else if let Some(env_val) = forced_env {
        format!("ICED_BACKEND={env_val}")
    } else {
        "wgpu_not_initialized_or_fallback".to_string()
    };
    RenderBackendStatus::TinySkiaFallback { reason }
}

struct PerfLogger {
    origin: Instant,
    file: Mutex<File>,
}

static PERF_LOGGER: OnceLock<Option<PerfLogger>> = OnceLock::new();

fn logger() -> Option<&'static PerfLogger> {
    if !cfg!(feature = "ui-acceptance") {
        return None;
    }
    PERF_LOGGER
        .get_or_init(|| {
            let path = std::env::var_os("TERRALINK_PERF_LOG")?;
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()?;
            Some(PerfLogger {
                origin: Instant::now(),
                file: Mutex::new(file),
            })
        })
        .as_ref()
}

pub fn perf_enabled() -> bool {
    logger().is_some()
}

pub fn record_event(event: &str, fields: serde_json::Value) {
    let Some(log) = logger() else {
        return;
    };
    let t_ms = log.origin.elapsed().as_secs_f64() * 1000.0;
    let line = json!({
        "t_ms": (t_ms * 1000.0).round() / 1000.0,
        "event": event,
        "data": fields,
    });
    if let Ok(mut f) = log.file.lock() {
        let _ = writeln!(f, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_status_distinguishes_hardware_software_and_cpu_fallback() {
        let hw = RenderBackendStatus::WgpuHardware {
            adapter: "NVIDIA GeForce RTX 5060 Laptop GPU".into(),
            backend: "Dx12".into(),
            device_type: "DiscreteGpu".into(),
            driver: "560".into(),
        };
        assert!(hw.is_hardware_gpu());
        assert!(hw.summary().contains("WGPU-Hardware"));

        let sw = RenderBackendStatus::WgpuSoftware {
            adapter: "Microsoft Basic Render Driver".into(),
            backend: "Dx12".into(),
            driver: "".into(),
        };
        assert!(!sw.is_hardware_gpu());
        assert!(sw.summary().contains("WGPU-SoftwareAdapter"));

        let cpu = RenderBackendStatus::TinySkiaFallback {
            reason: "NoAdapterFound".into(),
        };
        assert!(!cpu.is_hardware_gpu());
        assert!(cpu.summary().contains("Tiny-Skia-CPU-Fallback"));
    }
}
