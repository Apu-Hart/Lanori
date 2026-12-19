pub(crate) const TITLE_SIDE_INSET: f32 = 17.0;
pub(crate) const TITLE_TOP_INSET: f32 = 11.0;
pub(crate) const WINDOW_CONTROL_SIZE: f32 = 31.0;
pub(crate) const WINDOW_CONTROL_GAP: f32 = 3.0;
pub(crate) const WINDOW_CONTROL_INSET: f32 = 3.0;
pub(crate) const CONTROL_DOCK_WIDTH: f32 =
    4.0 * WINDOW_CONTROL_SIZE + 3.0 * WINDOW_CONTROL_GAP + 2.0 * WINDOW_CONTROL_INSET;
pub(crate) const CONTROL_DOCK_HEIGHT: f32 = WINDOW_CONTROL_SIZE + 2.0 * WINDOW_CONTROL_INSET;
pub(crate) const LOG_ARROW_CENTER_RIGHT: f32 =
    TITLE_SIDE_INSET + CONTROL_DOCK_WIDTH - WINDOW_CONTROL_INSET - WINDOW_CONTROL_SIZE * 0.5;

pub(crate) fn maximized() -> bool {
    #[cfg(windows)]
    {
        let hwnd = crate::win_native::find_main_hwnd();
        !hwnd.is_null() && unsafe { winapi::um::winuser::IsZoomed(hwnd) } != 0
    }
    #[cfg(not(windows))]
    { false }
}

#[cfg(windows)]
fn in_caption(width: f64, x: f64, y: f64) -> bool {
    let interactive_left = width - f64::from(TITLE_SIDE_INSET + CONTROL_DOCK_WIDTH);
    let logo_left = f64::from(TITLE_SIDE_INSET + 8.0);
    let logo_top = f64::from(TITLE_TOP_INSET + (CONTROL_DOCK_HEIGHT - 32.0) * 0.5);
    if (logo_left..logo_left + 32.0).contains(&x) && (logo_top..logo_top + 32.0).contains(&y) {
        return false;
    }
    (7.0..f64::from(TITLE_TOP_INSET + CONTROL_DOCK_HEIGHT)).contains(&y) && (14.0..interactive_left).contains(&x)
}

#[cfg(windows)]
pub(super) fn install(scale: f64) {
    use winapi::um::commctrl::SetWindowSubclass;

    let hwnd = crate::win_native::find_main_hwnd();
    if !hwnd.is_null() {
        let scale_milli = (scale * 1000.0).round() as usize;
        let preference: u32 = 2; // DWMWCP_ROUND
        let native_rounding = unsafe { winapi::um::dwmapi::DwmSetWindowAttribute(
            hwnd, 33, (&preference as *const u32).cast(), std::mem::size_of_val(&preference) as u32,
        ) } == 0;
        let flags = (scale_milli << 1) | usize::from(!native_rounding);
        if unsafe { SetWindowSubclass(hwnd, Some(hit_test), 1, flags) } != 0 && !native_rounding {
            apply_round_region(hwnd);
        }
    }
}

#[cfg(not(windows))]
pub(super) fn install(_: f64) {}

#[cfg(windows)]
fn apply_round_region(hwnd: winapi::shared::windef::HWND) {
    use std::ptr::null_mut;
    use winapi::shared::windef::RECT;
    use winapi::um::wingdi::{CreateRoundRectRgn, DeleteObject};
    use winapi::um::winuser::{GetDpiForWindow, GetWindowRect, IsIconic, IsZoomed, SetWindowRgn};

    unsafe {
        if IsIconic(hwnd) != 0 {
            return;
        }
        if IsZoomed(hwnd) != 0 {
            SetWindowRgn(hwnd, null_mut(), 1);
            return;
        }
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return;
        }
        let diameter = (16 * GetDpiForWindow(hwnd).max(96)).div_ceil(96) as i32;
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        let region = CreateRoundRectRgn(0, 0, width + 1, height + 1, diameter, diameter);
        if !region.is_null() && SetWindowRgn(hwnd, region, 1) == 0 {
            DeleteObject(region.cast());
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn hit_test(
    hwnd: winapi::shared::windef::HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
    id: usize,
    flags: usize,
) -> isize {
    use winapi::shared::windef::{POINT, RECT};
    use winapi::um::commctrl::{DefSubclassProc, RemoveWindowSubclass};
    use winapi::um::winuser::*;

    // Intercept only right-click menus on the custom title bar, keep taskbar and keyboard system menus
    if message == WM_NCRBUTTONUP && wparam == HTCAPTION as usize {
        let mut point = POINT { x: lparam as i16 as i32, y: (lparam >> 16) as i16 as i32 };
        if unsafe { ScreenToClient(hwnd, &mut point) } != 0 {
            let client = (point.x as u16 as isize) | ((point.y as u16 as isize) << 16);
            unsafe { PostMessageW(hwnd, WM_MOUSEMOVE, 0, client) };
            unsafe { PostMessageW(hwnd, WM_RBUTTONDOWN, 2, client) };
            unsafe { PostMessageW(hwnd, WM_RBUTTONUP, 0, client) };
            return 0;
        }
    }
    if message == WM_NCDESTROY {
        unsafe { RemoveWindowSubclass(hwnd, Some(hit_test), id) };
    }
    let inherited = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
    if message == WM_DPICHANGED {
        crate::win_native::update_window_theme_icon(hwnd);
    }
    if flags & 1 != 0 && matches!(message, WM_SIZE | WM_DPICHANGED) {
        apply_round_region(hwnd);
    }
    if message != WM_NCHITTEST || inherited != HTCLIENT as isize {
        return inherited;
    }

    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
        return inherited;
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let border = if unsafe { IsZoomed(hwnd) } != 0 {
        0
    } else {
        (6 * dpi).div_ceil(96) as i32
    };
    let x = lparam as i16 as i32;
    let y = (lparam >> 16) as i16 as i32;
    let horizontal = if x < rect.left + border {
        -1
    } else if x >= rect.right - border {
        1
    } else {
        0
    };
    let vertical = if y < rect.top + border {
        -1
    } else if y >= rect.bottom - border {
        1
    } else {
        0
    };
    if horizontal == 0 && vertical == 0 {
        let mut point = POINT { x, y };
        if unsafe { ScreenToClient(hwnd, &mut point) } != 0
            && unsafe { GetClientRect(hwnd, &mut rect) } != 0
        {
            let scale = f64::from(dpi) * (flags >> 1) as f64 / 96_000.0;
            let x = f64::from(point.x) / scale;
            let y = f64::from(point.y) / scale;
            if in_caption(f64::from(rect.right) / scale, x, y) {
                return HTCAPTION as isize;
            }
        }
    }
    (match (horizontal, vertical) {
        (-1, -1) => HTTOPLEFT,
        (1, -1) => HTTOPRIGHT,
        (-1, 1) => HTBOTTOMLEFT,
        (1, 1) => HTBOTTOMRIGHT,
        (-1, 0) => HTLEFT,
        (1, 0) => HTRIGHT,
        (0, -1) => HTTOP,
        (0, 1) => HTBOTTOM,
        _ => HTCLIENT,
    }) as isize
}


#[cfg(all(windows, test))]
mod tests {
    use super::*;

    #[test]
    fn caption_excludes_the_log_and_window_buttons() {
        for width in [680.0, 980.0, 1706.0] {
            let arrow_left = width - f64::from(TITLE_SIDE_INSET + CONTROL_DOCK_WIDTH);
            assert!(in_caption(width, arrow_left - 1.0, 30.0));
            assert!(!in_caption(width, arrow_left, 30.0));
            for index in 0..4 {
                let center = arrow_left + f64::from(WINDOW_CONTROL_INSET + WINDOW_CONTROL_SIZE * 0.5
                    + index as f32 * (WINDOW_CONTROL_SIZE + WINDOW_CONTROL_GAP));
                assert!(!in_caption(width, center, 30.0));
            }
            assert!(!in_caption(width, width - 40.0, 30.0));
        }
    }
}
