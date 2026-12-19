//! Windows native desktop helpers:
//! - Per-user named mutex single-instance guard and window focus (no HTTP port)
//! - DWM backdrop and rounded corners with fallback on RDP or non-composited desktops
//! - Native system tray (`Shell_NotifyIconW`) show, restore, and quit
//! - Native file picker (`GetOpenFileNameW`)
//! - `PrintWindow` capture (multi-DPI visual regression only)

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[cfg(windows)]
#[path = "tray_menu.rs"]
mod tray_menu;

pub const MAIN_WINDOW_TITLE: &str = "Lanori";

#[cfg(windows)]
static TRAY_THEME: Mutex<crate::ui::appearance::ThemePreset> =
    Mutex::new(crate::ui::appearance::ThemePreset::Midnight);

#[cfg(windows)]
const TRAY_THEME_CHANGED: u32 = winapi::um::winuser::WM_APP + 102;

pub fn set_tray_appearance(appearance: &crate::ui::appearance::Appearance) {
    #[cfg(windows)]
    {
        if let Ok(mut current) = TRAY_THEME.lock() {
            if *current == appearance.theme {
                return;
            }
            *current = appearance.theme;
        }
        update_window_theme_icon(find_main_hwnd());
        let tray = TRAY_HWND_RAW.load(Ordering::SeqCst);
        if tray != 0 {
            unsafe { winapi::um::winuser::PostMessageW(tray as _, TRAY_THEME_CHANGED, 0, 0) };
        }
    }
    #[cfg(not(windows))]
    let _ = appearance;
}

pub fn refresh_window_theme_icon() {
    #[cfg(windows)]
    update_window_theme_icon(find_main_hwnd());
}

#[cfg(windows)]
fn native_theme_icon(size: u32) -> winapi::shared::windef::HICON {
    use std::collections::BTreeMap;
    use std::io::Cursor;
    use std::sync::LazyLock;
    use winapi::um::winuser::{CreateIconFromResourceEx, LR_DEFAULTCOLOR};

    // Windows may keep the window icon handle after WM_SETICON returns.
    static ICONS: LazyLock<Mutex<BTreeMap<(u8, u32), usize>>> = LazyLock::new(Mutex::default);
    let size = [16_u32, 20, 24, 32, 40, 48, 64, 128, 256]
        .into_iter().min_by_key(|candidate| candidate.abs_diff(size)).unwrap_or(32);
    let theme = TRAY_THEME.lock().map(|theme| *theme).unwrap_or_default();
    let Ok(mut cache) = ICONS.lock() else { return std::ptr::null_mut() };
    let key = (theme as u8, size);
    if let Some(&icon) = cache.get(&key) {
        return icon as _;
    }
    let Some(image) = crate::ui::logo::system_image(theme, size) else { return std::ptr::null_mut() };
    let mut png = Cursor::new(Vec::new());
    if image.write_to(&mut png, image::ImageOutputFormat::Png).is_err() {
        return std::ptr::null_mut();
    }
    let mut png = png.into_inner();
    let icon = unsafe {
        CreateIconFromResourceEx(png.as_mut_ptr(), png.len() as u32, 1, 0x00030000,
            size as i32, size as i32, LR_DEFAULTCOLOR)
    };
    if !icon.is_null() {
        cache.insert(key, icon as usize);
    }
    icon
}

#[cfg(windows)]
pub(crate) fn update_window_theme_icon(hwnd: winapi::shared::windef::HWND) {
    use winapi::um::winuser::{GetDpiForWindow, ICON_BIG, ICON_SMALL, SendMessageW, WM_SETICON};
    if hwnd.is_null() {
        return;
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    for (slot, size) in [(ICON_SMALL, 16_u32), (ICON_BIG, 32_u32)] {
        let icon = native_theme_icon((size * dpi).div_ceil(96));
        if !icon.is_null() {
            unsafe { SendMessageW(hwnd, WM_SETICON, slot as usize, icon as isize) };
        }
    }
}

static TRAY_RESTORE_REQUESTED: AtomicBool = AtomicBool::new(false);
static TRAY_EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);
static TRAY_HWND_RAW: AtomicUsize = AtomicUsize::new(0);
static TRAY_TX: Mutex<Option<tokio::sync::mpsc::UnboundedSender<TrayAction>>> = Mutex::new(None);

fn emit_tray_action(action: TrayAction) {
    let sender = TRAY_TX.lock();
    if let Ok(guard) = &sender
        && let Some(tx) = guard.as_ref()
        && tx.send(action.clone()).is_ok()
    {
        return;
    }
    match action {
        TrayAction::Restore => TRAY_RESTORE_REQUESTED.store(true, Ordering::SeqCst),
        TrayAction::Exit => TRAY_EXIT_REQUESTED.store(true, Ordering::SeqCst),
    }
}

/// Register the async channel for native tray events so the UI never polls
pub fn take_tray_receiver() -> Option<tokio::sync::mpsc::UnboundedReceiver<TrayAction>> {
    let mut sender = TRAY_TX.lock().ok()?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    if TRAY_EXIT_REQUESTED.swap(false, Ordering::SeqCst) {
        let _ = tx.send(TrayAction::Exit);
    }
    if TRAY_RESTORE_REQUESTED.swap(false, Ordering::SeqCst) {
        let _ = tx.send(TrayAction::Restore);
    }
    *sender = Some(tx);
    Some(rx)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlassBackdropMode {
    DwmAcrylic,
    DwmMica,
    SoftwareFrostedFallback,
}

#[derive(Clone, Debug)]
pub enum TrayAction {
    Restore,
    Exit,
}

pub fn poll_tray_action() -> Option<TrayAction> {
    if TRAY_EXIT_REQUESTED.swap(false, Ordering::SeqCst) {
        return Some(TrayAction::Exit);
    }
    if TRAY_RESTORE_REQUESTED.swap(false, Ordering::SeqCst) {
        return Some(TrayAction::Restore);
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessIntegrityInfo {
    pub label: &'static str,
    pub rid: u32,
}

impl ProcessIntegrityInfo {
    pub fn is_low_or_below(&self) -> bool {
        self.rid < 0x2000
    }

    pub fn display(&self) -> String {
        format!("{} (S-1-16-{})", self.label, self.rid)
    }
}

#[cfg(target_os = "windows")]
pub fn query_process_integrity_level() -> Option<ProcessIntegrityInfo> {
    use winapi::um::handleapi::CloseHandle;
    use winapi::um::processthreadsapi::{GetCurrentProcess, OpenProcessToken};
    use winapi::um::securitybaseapi::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
    };
    use winapi::um::winnt::{TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel};

    let mut token = std::ptr::null_mut();
    let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if opened == 0 || token.is_null() {
        return None;
    }

    let mut needed: u32 = 0;
    unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            std::ptr::null_mut(),
            0,
            &mut needed,
        );
    }
    if needed == 0 || needed > 4096 {
        unsafe { CloseHandle(token) };
        return None;
    }

    let mut buf = vec![0u8; needed as usize];
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            buf.as_mut_ptr() as *mut _,
            needed,
            &mut needed,
        )
    };
    unsafe { CloseHandle(token) };
    if ok == 0 {
        return None;
    }

    let tml = unsafe { &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL) };
    if tml.Label.Sid.is_null() {
        return None;
    }
    let count_ptr = unsafe { GetSidSubAuthorityCount(tml.Label.Sid) };
    if count_ptr.is_null() {
        return None;
    }
    let count = unsafe { *count_ptr };
    if count == 0 {
        return None;
    }
    let rid = unsafe { *GetSidSubAuthority(tml.Label.Sid, (count - 1) as u32) };
    let label = match rid {
        0x0000..=0x0FFF => "Untrusted Mandatory Level",
        0x1000..=0x1FFF => "Low Mandatory Level",
        0x2000..=0x20FF => "Medium Mandatory Level",
        0x2100..=0x2FFF => "Medium Plus Mandatory Level",
        0x3000..=0x3FFF => "High Mandatory Level",
        _ => "System Mandatory Level",
    };
    Some(ProcessIntegrityInfo { label, rid })
}

#[cfg(not(target_os = "windows"))]
pub fn query_process_integrity_level() -> Option<ProcessIntegrityInfo> {
    None
}

/// Acquire a per-user Windows named mutex for single instance, focusing the existing window and returning `None` if already running
#[cfg(target_os = "windows")]
pub fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    use winapi::shared::winerror::ERROR_ALREADY_EXISTS;
    use winapi::um::errhandlingapi::GetLastError;
    use winapi::um::synchapi::CreateMutexW;

    let suffix = crate::paths::active_data_dir_override()
        .map(|dir| hex::encode(&crate::easytier::sha256_bytes_pub(dir.to_string_lossy().as_bytes())[..8]));
    let scope = suffix.map_or_else(|| "SingleInstance".to_owned(), |hash| format!("Instance_{hash}"));
    let mut guard = SingleInstanceGuard { handles: [std::ptr::null_mut(); 2] };
    // Older executables must not open the same identity and database concurrently.
    for (slot, prefix) in guard.handles.iter_mut().zip(["TerraLink_0_4_4", "Lanori"]) {
        let wide: Vec<u16> = format!("Local\\{prefix}_{scope}\0").encode_utf16().collect();
        let handle = unsafe { CreateMutexW(std::ptr::null_mut(), 1, wide.as_ptr()) };
        if handle.is_null() {
            return None;
        }
        if unsafe { GetLastError() == ERROR_ALREADY_EXISTS } {
            unsafe { winapi::um::handleapi::CloseHandle(handle) };
            wakeup_existing_window();
            return None;
        }
        *slot = handle;
    }
    Some(guard)
}

#[cfg(not(target_os = "windows"))]
pub fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    Some(SingleInstanceGuard {})
}

pub struct SingleInstanceGuard {
    #[cfg(target_os = "windows")]
    handles: [winapi::um::winnt::HANDLE; 2],
}

#[cfg(target_os = "windows")]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        for handle in self.handles.into_iter().filter(|handle| !handle.is_null()) {
            unsafe {
                winapi::um::synchapi::ReleaseMutex(handle);
                winapi::um::handleapi::CloseHandle(handle);
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn window_binding(brand: &str) -> Vec<u16> {
    let suffix = crate::paths::active_data_dir_override()
        .map(|dir| hex::encode(&crate::easytier::sha256_bytes_pub(dir.to_string_lossy().as_bytes())[..8]))
        .unwrap_or_default();
    format!("{brand}_Window_{suffix}\0").encode_utf16().collect()
}

#[cfg(target_os = "windows")]
pub fn find_main_hwnd() -> winapi::shared::windef::HWND {
    use winapi::shared::minwindef::{BOOL, FALSE, LPARAM, TRUE};
    use winapi::shared::windef::HWND;
    use winapi::um::processthreadsapi::GetCurrentThreadId;
    use winapi::um::winuser::{
        EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
        SendMessageTimeoutW, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_GETTEXT,
    };

    unsafe extern "system" fn owned_window(hwnd: HWND, param: LPARAM) -> BOOL {
        let result = unsafe { &mut *(param as *mut HWND) };
        let mut pid = 0;
        let tid = unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if pid != std::process::id() { return TRUE; }
        let mut name = [0u16; 64];
        let len = if tid == unsafe { GetCurrentThreadId() } {
            unsafe { GetWindowTextW(hwnd, name.as_mut_ptr(), name.len() as i32) }.max(0) as usize
        } else {
            // Skip invisible renderer helper windows without a message pump so `GetWindowTextW` cannot hang
            if unsafe { IsWindowVisible(hwnd) } == 0 {
                return TRUE;
            }
            let mut length = 0;
            let handled = unsafe {
                SendMessageTimeoutW(hwnd, WM_GETTEXT, name.len(), name.as_mut_ptr() as LPARAM,
                    SMTO_ABORTIFHUNG | SMTO_BLOCK, 50, &mut length)
            };
            if handled == 0 { return TRUE; }
            length.min(name.len() - 1)
        };
        if len > 0 && String::from_utf16_lossy(&name[..len]) == MAIN_WINDOW_TITLE {
            *result = hwnd;
            return FALSE;
        }
        TRUE
    }
    let mut hwnd = std::ptr::null_mut();
    unsafe { EnumWindows(Some(owned_window), &mut hwnd as *mut HWND as LPARAM) };
    hwnd
}

#[cfg(target_os = "windows")]
pub fn bind_main_window() {
    let hwnd = find_main_hwnd();
    if !hwnd.is_null() {
        for brand in [MAIN_WINDOW_TITLE, "TerraLink"] {
            unsafe { winapi::um::winuser::SetPropW(hwnd, window_binding(brand).as_ptr(), 1usize as _) };
        }
        update_window_theme_icon(hwnd);
    }
}

#[cfg(not(target_os = "windows"))]
pub fn bind_main_window() {}

#[cfg(target_os = "windows")]
fn wakeup_existing_window() {
    use winapi::shared::minwindef::{BOOL, FALSE, LPARAM, TRUE};
    use winapi::shared::windef::HWND;
    use winapi::um::winuser::{EnumWindows, GetPropW, SW_RESTORE, SetForegroundWindow, ShowWindow};

    unsafe extern "system" fn restore(hwnd: HWND, param: LPARAM) -> BOOL {
        if unsafe { GetPropW(hwnd, param as *const u16) }.is_null() { return TRUE; }
        unsafe {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
        FALSE
    }
    for brand in [MAIN_WINDOW_TITLE, "TerraLink"] {
        let binding = window_binding(brand);
        if unsafe { EnumWindows(Some(restore), binding.as_ptr() as LPARAM) } == 0 {
            break;
        }
    }
}

#[cfg(target_os = "windows")]
pub fn bind_owned_core(child: &std::process::Child) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use winapi::um::handleapi::CloseHandle;
    use winapi::um::jobapi2::{AssignProcessToJobObject, CreateJobObjectW, SetInformationJobObject};
    use winapi::um::winnt::{JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation};

    static JOB: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let job = JOB.get_or_init(|| unsafe {
        let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
        if job.is_null() { return None; }
        let mut settings: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        settings.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&mut settings as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&settings) as u32) == 0
        {
            CloseHandle(job);
            return None;
        }
        Some(job as usize)
    });
    let Some(job) = *job else {
        return Err(std::io::Error::other("cannot create the owned EasyTier process job"));
    };
    if unsafe { AssignProcessToJobObject(job as _, child.as_raw_handle().cast()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub fn main_window_visible() -> bool {
    #[cfg(target_os = "windows")]
    {
        let hwnd = find_main_hwnd();
        !hwnd.is_null() && unsafe { winapi::um::winuser::IsWindowVisible(hwnd) } != 0
    }
    #[cfg(not(target_os = "windows"))]
    { false }
}

pub fn tray_available() -> bool {
    #[cfg(target_os = "windows")]
    { TRAY_HWND_RAW.load(Ordering::SeqCst) != 0 }
    #[cfg(not(target_os = "windows"))]
    { false }
}

pub fn stop_system_tray() {
    #[cfg(target_os = "windows")]
    {
        use winapi::um::winuser::{PostMessageW, WM_CLOSE};
        let hwnd = TRAY_HWND_RAW.load(Ordering::SeqCst);
        if hwnd != 0 { unsafe { PostMessageW(hwnd as _, WM_CLOSE, 0, 0) }; }
    }
}

pub fn reduced_motion() -> bool {
    #[cfg(target_os = "windows")]
    {
        use winapi::um::winuser::{SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW};
        let mut enabled = 1i32;
        let ok = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0,
            (&mut enabled as *mut i32).cast(), 0) };
        ok != 0 && enabled == 0
    }
    #[cfg(not(target_os = "windows"))]
    { false }
}

/// Apply Windows 11 DWM rounded corners and Acrylic/Mica backdrop with safe fallback on RDP or older OS
#[cfg(target_os = "windows")]
pub fn apply_dwm_liquid_glass() -> GlassBackdropMode {
    use winapi::um::dwmapi::{DwmIsCompositionEnabled, DwmSetWindowAttribute};
    use winapi::um::winuser::{GetSystemMetrics, SM_REMOTESESSION};

    let is_rdp = unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 };
    let mut dwm_enabled: i32 = 0;
    let comp_ok = unsafe { DwmIsCompositionEnabled(&mut dwm_enabled) == 0 && dwm_enabled != 0 };
    if is_rdp || !comp_ok {
        return GlassBackdropMode::SoftwareFrostedFallback;
    }

    let hwnd = find_main_hwnd();
    if hwnd.is_null() {
        return GlassBackdropMode::SoftwareFrostedFallback;
    }
    unsafe {
        // `DWMWA_SYSTEMBACKDROP_TYPE = 38`: try Acrylic (3) first, fall back to Mica (2)
        let acrylic: u32 = 3;
        if DwmSetWindowAttribute(
            hwnd,
            38,
            &acrylic as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        ) == 0
        {
            return GlassBackdropMode::DwmAcrylic;
        }
        let mica: u32 = 2;
        if DwmSetWindowAttribute(
            hwnd,
            38,
            &mica as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        ) == 0
        {
            return GlassBackdropMode::DwmMica;
        }
    }
    GlassBackdropMode::SoftwareFrostedFallback
}

#[cfg(not(target_os = "windows"))]
pub fn apply_dwm_liquid_glass() -> GlassBackdropMode {
    GlassBackdropMode::SoftwareFrostedFallback
}

/// Run the Windows notification icon on its own message loop
#[cfg(target_os = "windows")]
pub fn start_system_tray() {
    std::thread::spawn(|| {
        use std::cell::Cell;
        use std::mem::{size_of, zeroed};
        use std::ptr::{null, null_mut};

        use winapi::shared::minwindef::{LPARAM, LRESULT, UINT, WPARAM};
        use winapi::shared::windef::HWND;
        use winapi::um::libloaderapi::GetModuleHandleW;
        use winapi::um::shellapi::*;
        use winapi::um::winuser::*;

        const CALLBACK: UINT = WM_APP + 101;
        const ICON_ID: UINT = 1;

        thread_local! {
            static TASKBAR_CREATED: Cell<UINT> = const { Cell::new(0) };
        }

        fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
            NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: ICON_ID,
                ..unsafe { zeroed() }
            }
        }

        fn add_icon(hwnd: HWND) -> bool {
            let mut icon = icon_data(hwnd);
            let instance = unsafe { GetModuleHandleW(null()) };
            icon.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
            icon.uCallbackMessage = CALLBACK;
            icon.hIcon = native_theme_icon((16 * unsafe { GetDpiForWindow(hwnd) }.max(96)).div_ceil(96));
            if icon.hIcon.is_null() {
                icon.hIcon = unsafe { LoadIconW(instance, 1 as *const u16) };
            }
            if icon.hIcon.is_null() {
                icon.hIcon = unsafe { LoadIconW(null_mut(), IDI_APPLICATION) };
            }
            for (dst, ch) in icon.szTip.iter_mut().zip(MAIN_WINDOW_TITLE.encode_utf16()) {
                *dst = ch;
            }
            if unsafe { Shell_NotifyIconW(NIM_ADD, &mut icon) } == 0 {
                logging!("tray", @WARN "Notification icon registration failed");
                return false;
            }
            unsafe { *icon.u.uVersion_mut() = NOTIFYICON_VERSION_4 };
            let version4 = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &mut icon) } != 0;
            logging!("tray", "Notification icon registered (version 4: {version4})");
            true
        }

        unsafe extern "system" fn wnd_proc(
            hwnd: HWND,
            msg: UINT,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            match msg {
                TRAY_THEME_CHANGED | WM_DPICHANGED => {
                    let mut icon = icon_data(hwnd);
                    icon.uFlags = NIF_ICON;
                    icon.hIcon = native_theme_icon((16 * unsafe { GetDpiForWindow(hwnd) }.max(96)).div_ceil(96));
                    if !icon.hIcon.is_null() {
                        let updated = unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut icon) } != 0;
                        if !updated {
                            logging!("tray", @WARN "Notification icon update failed");
                        }
                        #[cfg(feature = "ui-acceptance")]
                        crate::renderer::diagnostics::record_event("tray_theme_icon", serde_json::json!({
                            "updated": updated, "theme": TRAY_THEME.lock().map(|theme| *theme).ok(),
                        }));
                    }
                    return 0;
                }
                WM_CLOSE => {
                    tray_menu::shutdown();
                    unsafe {
                        Shell_NotifyIconW(NIM_DELETE, &mut icon_data(hwnd));
                        DestroyWindow(hwnd);
                    }
                    return 0;
                }
                WM_DESTROY => {
                    unsafe { PostQuitMessage(0) };
                    return 0;
                }
                CALLBACK => {
                    let packed = lparam as UINT;
                    let version4 = packed >> 16 == ICON_ID;
                    if !version4 && (packed >> 16 != 0 || wparam != ICON_ID as WPARAM) {
                        return 0;
                    }
                    let event = packed & 0xffff;
                    match event {
                        WM_CONTEXTMENU | WM_RBUTTONUP => {
                            let theme = TRAY_THEME.lock().map(|theme| *theme).unwrap_or_default();
                            tray_menu::show(hwnd, ICON_ID, event, version4.then_some(wparam), theme.visual());
                        }
                        NIN_SELECT | NIN_KEYSELECT => {
                            tray_menu::dismiss();
                            emit_tray_action(TrayAction::Restore);
                        }
                        WM_LBUTTONUP | WM_LBUTTONDBLCLK if !version4 => {
                            tray_menu::dismiss();
                            emit_tray_action(TrayAction::Restore);
                        }
                        _ => {}
                    }
                    return 0;
                }
                _ => {}
            }
            if msg != 0 && TASKBAR_CREATED.get() == msg {
                tray_menu::dismiss();
                add_icon(hwnd);
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        let class_name: Vec<u16> = "LanoriTrayWindow\0".encode_utf16().collect();
        let taskbar_created: Vec<u16> = "TaskbarCreated\0".encode_utf16().collect();
        TASKBAR_CREATED.set(unsafe { RegisterWindowMessageW(taskbar_created.as_ptr()) });
        let instance = unsafe { GetModuleHandleW(null()) };
        let class = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: instance,
            lpszClassName: class_name.as_ptr(),
            ..unsafe { zeroed() }
        };
        unsafe { RegisterClassW(&class) };

        // `TaskbarCreated` is broadcast only to top-level windows
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_name.as_ptr(),
                class_name.as_ptr(),
                WS_POPUP,
                0, 0, 0, 0,
                null_mut(),
                null_mut(),
                instance,
                null_mut(),
            )
        };
        if hwnd.is_null() {
            logging!("tray", @WARN "Notification window creation failed");
            return;
        }

        TRAY_HWND_RAW.store(hwnd as usize, Ordering::SeqCst);
        add_icon(hwnd);

        let mut msg: MSG = unsafe { zeroed() };
        while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        tray_menu::shutdown();
        TRAY_HWND_RAW.store(0, Ordering::SeqCst);
    });
}

/// Show a native Windows balloon notification (`NIF_INFO`) via the tray icon

#[cfg(target_os = "windows")]
pub fn show_windows_notification(title: &str, body: &str) {
    use winapi::shared::windef::HWND;
    use winapi::um::shellapi::{NIF_INFO, NIIF_INFO, NIIF_USER, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW};
    let raw = TRAY_HWND_RAW.load(Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = raw as HWND;
    nid.uID = 1;
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_INFO;
    nid.hBalloonIcon = native_theme_icon(32);
    if !nid.hBalloonIcon.is_null() {
        nid.dwInfoFlags = NIIF_USER;
    }
    for (dst, ch) in nid.szInfoTitle.iter_mut().take(63).zip(title.encode_utf16()) {
        *dst = ch;
    }
    for (dst, ch) in nid.szInfo.iter_mut().take(255).zip(body.encode_utf16()) {
        *dst = ch;
    }
    unsafe {
        Shell_NotifyIconW(NIM_MODIFY, &mut nid);
    }
}

#[cfg(not(target_os = "windows"))]
pub fn show_windows_notification(_title: &str, _body: &str) {}

#[cfg(not(target_os = "windows"))]
pub fn start_system_tray() {}

/// Open `https://` URLs only in the default browser, never execute local paths
pub fn open_external_https_url(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("仅允许打开 HTTPS 链接".into());
    }
    #[cfg(target_os = "windows")]
    {
        use winapi::um::shellapi::ShellExecuteW;
        use winapi::um::winuser::SW_SHOWNORMAL;
        let w: Vec<u16> = url.encode_utf16().chain([0]).collect();
        let res = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                std::ptr::null(),
                w.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        } as usize;
        if res > 32 {
            Ok(())
        } else {
            Err("无法打开浏览器".into())
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        open::that(url).map_err(|_| "无法打开浏览器".to_string())
    }
}

pub fn open_directory_in_explorer(dir: &Path) -> Result<(), String> {
    if !dir.is_dir() {
        return Err("目录不存在".into());
    }
    #[cfg(target_os = "windows")]
    {
        use winapi::um::shellapi::ShellExecuteW;
        use winapi::um::winuser::SW_SHOWNORMAL;
        let w: Vec<u16> = dir.to_string_lossy().encode_utf16().chain([0]).collect();
        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        let res = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                w.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        } as usize;
        if res > 32 { Ok(()) } else { Err("无法打开目录".into()) }
    }
    #[cfg(not(target_os = "windows"))]
    {
        open::that(dir).map_err(|_| "无法打开目录".to_string())
    }
}

/// Open the Windows native file picker for static avatar images (PNG/JPG/WebP)


#[cfg(target_os = "windows")]
pub fn current_rss_mb() -> f64 {
    unsafe {
        let mut pmc: winapi::um::psapi::PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<winapi::um::psapi::PROCESS_MEMORY_COUNTERS>() as u32;
        let h = winapi::um::processthreadsapi::GetCurrentProcess();
        if winapi::um::psapi::GetProcessMemoryInfo(h, &mut pmc, pmc.cb) != 0 {
            pmc.WorkingSetSize as f64 / (1024.0 * 1024.0)
        } else {
            0.0
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn current_rss_mb() -> f64 {
    0.0
}

