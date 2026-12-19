// Lanori
// Maintained by Apu-Hart

#![cfg_attr(all(target_os = "windows"), windows_subsystem = "windows")]
#![feature(panic_backtrace_config, const_convert, const_trait_impl)]

#[cfg(not(any(
    target_os = "windows",
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd"
)))]
compile_error!("Lanori Executable is intended for Windows, Linux, macOS and FreeBSD.");

#[macro_export]
macro_rules! logging {
    ($prefix:expr, @$level:ident $format:literal $($arg:tt)*) => {{
        #[cfg(windows)]
        crate::logging_windows::write(stringify!($level), $prefix, $format, std::format_args!($format $($arg)*));
        #[cfg(not(windows))]
        std::println!("{} [{}] {}", stringify!($level), $prefix, std::format_args!($format $($arg)*));
    }};
    ($prefix:expr, $format:literal $($arg:tt)*) => {
        logging!($prefix, @INFO $format $($arg)*)
    };
}

extern crate core;

use chrono::{Datelike, FixedOffset, TimeZone, Timelike, Utc};
use lazy_static::lazy_static;
use std::{
    env,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::PathBuf,
};

pub mod app;
pub mod config;
mod storage;
mod session_temp;
mod release_channel;
pub mod controller;
pub mod easytier;
pub mod identity;
pub mod net;
pub mod paths;
pub mod platform;
pub mod renderer;
pub mod room_controller;
pub mod runtime_assets;
pub mod secure_room;
pub mod session;
pub mod scaffolding;
pub mod ui;
#[cfg(not(target_os = "android"))]
mod skins;
pub mod win_native;

#[cfg(target_family = "windows")]
pub mod logging_windows;

mod mc;
mod ports;

pub const MOTD: &str = "§a点击加入房间";

lazy_static! {
    pub static ref APP_PATHS: paths::AppPaths = {
        match paths::AppPaths::resolve() {
            Ok(p) => p,
            Err(error) => {
                let detail = format_startup_data_dir_error(&error);
                #[cfg(target_os = "windows")]
                windows_launch_message(&detail);
                #[cfg(not(target_os = "windows"))]
                eprintln!("{detail}");
                std::process::exit(1);
            }
        }
    };
    pub static ref FILE_ROOT: PathBuf = APP_PATHS.root.clone();
    static ref MACHINE_ID_FILE: PathBuf = APP_PATHS.identity.join("scaffolding-peer-id");
    pub static ref EASYTIER_DIR: PathBuf = APP_PATHS.runtime.clone();
    static ref LOGGING_FILE: PathBuf = {
        let now = chrono::Local::now();
        APP_PATHS.logs.join(format!(
            "lanori-{:04}{:02}{:02}-{:02}{:02}{:02}-{}.log",
            now.year(),
            now.month(),
            now.day(),
            now.hour(),
            now.minute(),
            now.second(),
            std::process::id()
        ))
    };
    static ref ADDRESSES: Vec<IpAddr> = {
        let mut addresses: Vec<IpAddr> = vec![];

        if let Ok(networks) = local_ip_address::list_afinet_netifas() {
            logging!("Net", "Enumerated {} local network addresses", networks.len());

            for (_, address) in networks.into_iter() {
                match address {
                    IpAddr::V4(ip) => {
                        let parts = ip.octets();
                        if !(parts[0] == 10 && parts[1] == 144 && parts[2] == 144)
                            && ip != Ipv4Addr::LOCALHOST
                            && ip != Ipv4Addr::UNSPECIFIED
                        {
                            addresses.push(address);
                        }
                    }
                    IpAddr::V6(ip) => {
                        if ip != Ipv6Addr::LOCALHOST && ip != Ipv6Addr::UNSPECIFIED {
                            addresses.push(address);
                        }
                    }
                };
            }
        }

        addresses.push(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        addresses.push(IpAddr::V6(Ipv6Addr::UNSPECIFIED));

        addresses.sort_by(|ip1, ip2| ip2.cmp(ip1));
        addresses
    };
}

fn attach_parent_console_if_needed() {
    #[cfg(target_family = "windows")]
    {
        use winapi::um::{
            handleapi::INVALID_HANDLE_VALUE, processenv::GetStdHandle, winbase::STD_OUTPUT_HANDLE,
            wincon::AttachConsole,
        };
        let stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        if stdout.is_null() || stdout == INVALID_HANDLE_VALUE {
            unsafe { AttachConsole(u32::MAX) };
        }
    }
}

fn main() {
    #[cfg(windows)]
    if let Some(status) = release_channel::install::handle_helper(&env::args_os().skip(1).collect::<Vec<_>>()) {
        std::process::exit(status);
    }
    let arguments = env::args().skip(1).collect::<Vec<_>>();
    if let Some(first) = arguments.first().map(|s| s.as_str()) {
        match first {
            "--version" => {
                attach_parent_console_if_needed();
                println!("Lanori {}", env!("TERRACOTTA_VERSION"));
                return;
            }
            "--help" | "-h" => {
                attach_parent_console_if_needed();
                println!("Lanori {}", env!("TERRACOTTA_VERSION"));
                println!("Usage: Lanori [OPTIONS]");
                println!("  --help      Show this help message");
                println!("  --version   Show the Lanori version");
                return;
            }
            "--hmcl" | "--hmcl2" => {
                attach_parent_console_if_needed();
                eprintln!("当前版本不再支持本地网页与 HMCL HTTP 桥接模式，请直接启动原生桌面端");
                std::process::exit(2);
            }
            _ => {}
        }
    }

    cfg_if::cfg_if! {
        if #[cfg(debug_assertions)] {
            std::panic::set_backtrace_style(std::panic::BacktraceStyle::Short);
        } else {
            std::panic::set_backtrace_style(std::panic::BacktraceStyle::Full);
        }
    }

    // Isolated data roots have separate single-instance locks.
    let _instance_guard = match win_native::acquire_single_instance() {
        Some(guard) => guard,
        None => {
            // Woke the existing window, time to step aside (˶ᵔ ᵕ ᵔ˶)
            return;
        }
    };

    // Prepare the data directory and logging before starting services
    let _ = &*APP_PATHS;
    #[cfg(windows)]
    logging_windows::start(&LOGGING_FILE);
    if let Err(error) = session_temp::reap_stale(&APP_PATHS) {
        logging!("Temp", "Could not clean old session directories: {}", error);
    }

    logging!(
        "UI",
        "Starting Lanori v{}, compiled at {}, EasyTier {}, Target {}-{}-{}-{}",
        env!("TERRACOTTA_VERSION"),
        Utc.timestamp_millis_opt(timestamp::compile_time!() as i64)
            .unwrap()
            .with_timezone(&FixedOffset::east_opt(8 * 3600).unwrap())
            .format("%Y-%m-%d %H:%M:%S"),
        env!("TERRACOTTA_ET_VERSION"),
        env!("CARGO_CFG_TARGET_ARCH"),
        env!("CARGO_CFG_TARGET_VENDOR"),
        env!("CARGO_CFG_TARGET_OS"),
        env!("CARGO_CFG_TARGET_ENV"),
    );

    if let Err(err) = ui::run_native_app() {
        logging!("UI", "Native UI exited with error: {}", err);
        #[cfg(target_os = "windows")]
        windows_launch_message(&format!("Lanori 窗口启动失败\n\n{err}"));
    }

    controller::shutdown_desktop_room();
    easytier::cleanup();
    logging!("UI", "Lanori exited cleanly");
    #[cfg(windows)]
    logging_windows::flush();
}

fn format_startup_data_dir_error(error: &std::io::Error) -> String {
    let exe = env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let override_info = paths::active_data_dir_override()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "未设置（默认使用 %APPDATA% 下的应用目录）".to_string());
    let il = win_native::query_process_integrity_level();
    let il_str = il
        .as_ref()
        .map(|i| i.display())
        .unwrap_or_else(|| "未知".to_string());

    let mut msg = format!(
        "无法初始化 Lanori 数据目录\n\n原因: {error}\n程序路径: {exe}\n数据目录配置: {override_info}\n进程完整性级别: {il_str}"
    );
    if il.as_ref().is_some_and(|i| i.is_low_or_below()) {
        msg.push_str(
            "\n\n诊断: 当前进程被 Windows 降级为低完整性级别，禁止写入标准 %APPDATA% 目录（通常因为程序位于带 Low Mandatory Level 标签或沙箱受限的目录）。请将 EXE 复制到普通目录（如桌面或个人文件夹）后重新运行，无需修改系统权限或关闭安全防护。",
        );
    }
    msg
}

#[cfg(target_os = "windows")]
fn windows_launch_message(message: &str) {
    use winapi::um::winuser::{MB_ICONERROR, MB_OK, MessageBoxW};

    let title: Vec<u16> = "Lanori\0".encode_utf16().collect();
    let text: Vec<u16> = message.encode_utf16().chain([0]).collect();
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        )
    };
}
