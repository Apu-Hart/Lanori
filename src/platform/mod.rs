//! Platform-native desktop boundary
//!
//! Delegates Windows features (DPAPI, DWM, Win32 tray, integrity level) to `crate::win_native`,
//! keeps Linux/macOS font and XDG/AppKit paths isolated from shared UI code

use iced::Font;
use std::path::Path;

#[cfg(not(target_os = "android"))]
pub mod skin_files;
pub(crate) mod window_frame;

pub use crate::win_native::{
    GlassBackdropMode, MAIN_WINDOW_TITLE, ProcessIntegrityInfo, TrayAction,
    refresh_window_theme_icon, set_tray_appearance,
};

pub struct PlatformFont {
    pub bytes: Vec<u8>,
    pub family: Font,
}

pub fn load_ui_font() -> PlatformFont {
    use std::io::Read;

    let data = include_bytes!(concat!(env!("OUT_DIR"), "/LanoriSans-Regular.ttf.z"));
    let mut decoder = flate2::read::ZlibDecoder::new(data.as_slice());
    let mut bytes = Vec::new();
    decoder.read_to_end(&mut bytes).expect("decode embedded Lanori Sans");
    if crate::renderer::diagnostics::perf_enabled() {
        crate::renderer::diagnostics::record_event("ui_font_layout", serde_json::json!({
            "compressed_bytes": data.len(), "decoded_bytes": bytes.len(),
        }));
    }
    PlatformFont {
        bytes,
        family: Font::with_name("Lanori Sans"),
    }
}

pub fn apply_window_backdrop() -> GlassBackdropMode {
    crate::win_native::apply_dwm_liquid_glass()
}

pub fn ui_scale() -> f64 {
    std::env::var("TERRALINK_UI_SCALE")
        .ok()
        .and_then(|scale| scale.parse().ok())
        .filter(|scale| (0.75..=2.5).contains(scale))
        .unwrap_or(1.0)
}

pub fn bind_main_window() {
    crate::win_native::bind_main_window();
    window_frame::install(ui_scale());
}

pub fn main_window_visible() -> bool {
    crate::win_native::main_window_visible()
}

pub fn reduced_motion() -> bool {
    crate::win_native::reduced_motion()
}

pub fn current_rss_mb() -> f64 {
    crate::win_native::current_rss_mb()
}

pub fn query_process_integrity_level() -> Option<ProcessIntegrityInfo> {
    crate::win_native::query_process_integrity_level()
}

pub fn start_system_tray() {
    crate::win_native::start_system_tray();
}

pub fn stop_system_tray() {
    crate::win_native::stop_system_tray();
}

pub fn tray_available() -> bool {
    crate::win_native::tray_available()
}

pub fn poll_tray_action() -> Option<TrayAction> {
    crate::win_native::poll_tray_action()
}

pub fn take_tray_receiver() -> Option<tokio::sync::mpsc::UnboundedReceiver<TrayAction>> {
    crate::win_native::take_tray_receiver()
}

pub fn show_notification(title: &str, body: &str) {
    crate::win_native::show_windows_notification(title, body);
}

pub fn open_external_https_url(url: &str) -> Result<(), String> {
    crate::win_native::open_external_https_url(url)
}

pub fn open_directory_in_explorer(dir: &Path) -> Result<(), String> {
    crate::win_native::open_directory_in_explorer(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_font_is_bundled() {
        assert_eq!(load_ui_font().bytes, include_bytes!("../../assets/fonts/LanoriSans-Regular.ttf"));
    }
}
