use std::cell::{Cell, RefCell};
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::time::{Duration, Instant};

use iced::Color;
use iced::widget::image::Handle;
use image::{GrayImage, RgbImage, imageops};
use winapi::shared::minwindef::{DWORD, HINSTANCE, LPARAM, LRESULT, UINT, WPARAM};
use winapi::shared::ntdef::LONG;
use winapi::shared::windef::{HBITMAP, HDC, HGDIOBJ, HHOOK, HWINEVENTHOOK, HWND, POINT, RECT, SIZE};
use winapi::um::{libloaderapi::GetModuleHandleW, wingdi::*, winuser::*};

use crate::ui::appearance::{Visual, mix};
use crate::ui::icons::{IconKind, icon_handle};
use crate::ui::theme::{DANGER, TEXT_PRIMARY};

use super::{TrayAction, emit_tray_action};

#[path = "tray_position.rs"]
mod position;

const DISMISS: UINT = WM_APP + 1;
const LABELS: [(&str, IconKind); 2] = [("打开软件", IconKind::External), ("退出软件", IconKind::Close)];

thread_local! {
    static WINDOW: Cell<HWND> = const { Cell::new(null_mut()) };
    static OPEN: RefCell<Option<Rc<Menu>>> = const { RefCell::new(None) };
    static GENERATION: Cell<u16> = const { Cell::new(0) };
    static RBUTTON_DISMISS: Cell<Option<(Instant, POINT)>> = const { Cell::new(None) };
}

pub(super) fn show(
    owner: HWND,
    icon_id: UINT,
    event: UINT,
    packed: Option<WPARAM>,
    visual: Visual,
) {
    if OPEN.with_borrow(Option::is_some) {
        return;
    }
    let Some(anchor) = position::anchor(owner, icon_id, event, packed) else {
        logging!("tray", @WARN "Could not locate the tray trigger");
        return;
    };
    if let Some((at, pt)) = RBUTTON_DISMISS.get() {
        if at.elapsed() <= Duration::from_millis(500)
            && (anchor.point.x - pt.x).abs() <= 48
            && (anchor.point.y - pt.y).abs() <= 48
        {
            if event == WM_CONTEXTMENU {
                RBUTTON_DISMISS.set(None);
            }
            return;
        }
        RBUTTON_DISMISS.set(None);
    }
    let instance = unsafe { GetModuleHandleW(null()) };
    let hwnd = WINDOW.get();
    let hwnd = if hwnd.is_null() {
        let hwnd = create_window(instance, owner);
        if hwnd.is_null() {
            logging!("tray", @WARN "Could not create the tray popup");
            return;
        }
        WINDOW.set(hwnd);
        hwnd
    } else {
        hwnd
    };

    let monitor = unsafe { MonitorFromPoint(anchor.point, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..unsafe { zeroed() }
    };
    if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        logging!("tray", @WARN "Could not locate the tray monitor");
        return;
    }
    // Place the hidden window on the target monitor before reading its DPI
    if unsafe {
        SetWindowPos(
            hwnd,
            null_mut(),
            anchor.point.x,
            anchor.point.y,
            1,
            1,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    } == 0
    {
        logging!("tray", @WARN "Could not position the tray popup");
        return;
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) }.clamp(96, 576);
    let Some(bounds) = position::place(anchor, info.rcMonitor, info.rcWork, dpi) else {
        logging!("tray", @WARN "No usable space for the tray popup");
        return;
    };
    let Some(menu) = Menu::new(hwnd, bounds, dpi as f32 / 96.0, visual) else {
        logging!("tray", @WARN "Could not prepare the tray popup");
        return;
    };
    let menu = Rc::new(menu);
    if !menu.paint() {
        logging!("tray", @WARN "Could not compose the tray popup: {}", std::io::Error::last_os_error());
        return;
    }
    OPEN.with_borrow_mut(|slot| *slot = Some(Rc::clone(&menu)));
    menu.mouse_hook
        .set(unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(outside_click), instance, 0) });
    if menu.mouse_hook.get().is_null() {
        logging!("tray", @WARN "Could not register tray outside-click handling: {}", std::io::Error::last_os_error());
    }
    // Activate the toolwindow popup so it receives standard focus and system-key messages like a native menu.
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
    }
    if !OPEN.with_borrow(|slot| slot.as_ref().is_some_and(|open| Rc::ptr_eq(open, &menu))) {
        return;
    }
    if unsafe { IsWindowVisible(hwnd) } == 0 {
        dismiss();
        logging!("tray", @WARN "Could not show the tray popup");
        return;
    }
    let registered = unsafe {
        RegisterHotKey(
            hwnd,
            i32::from(menu.generation),
            MOD_NOREPEAT as UINT,
            VK_ESCAPE as UINT,
        )
    } != 0;
    menu.escape_registered.set(registered);
    let fg_hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_CAPTURESTART,
            null_mut(),
            Some(foreground_changed),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    menu.foreground_hook.set(fg_hook);
    let focused = unsafe { GetForegroundWindow() } == hwnd;
    if !registered && !focused {
        logging!("tray", @WARN "Could not register tray Escape shortcut");
    }
    logging!("tray", @DEBUG "Tray popup shown (focused: {focused})");
}

pub(super) fn dismiss() {
    let Some(menu) = OPEN.with_borrow_mut(Option::take) else {
        return;
    };
    menu.release_input();
    unsafe { ShowWindow(menu.hwnd, SW_HIDE) };
}

pub(super) fn shutdown() {
    dismiss();
    let hwnd = WINDOW.replace(null_mut());
    if !hwnd.is_null() {
        unsafe { DestroyWindow(hwnd) };
    }
}

fn create_window(instance: HINSTANCE, owner: HWND) -> HWND {
    let name: Vec<u16> = "LanoriTrayMenu\0".encode_utf16().collect();
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        lpszClassName: name.as_ptr(),
        ..unsafe { zeroed() }
    };
    unsafe {
        RegisterClassW(&class);
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            name.as_ptr(),
            null(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            owner,
            null_mut(),
            instance,
            null_mut(),
        )
    }
}

unsafe extern "system" fn outside_click(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION
        && matches!(
            wparam as UINT,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
        )
        && let Some(menu) = OPEN.with_borrow(Clone::clone)
    {
        let point = unsafe { (*(lparam as *const MSLLHOOKSTRUCT)).pt };
        let x = (point.x - menu.origin.x) as f32;
        let y = (point.y - menu.origin.y) as f32;
        if rounded_distance(x, y, menu.bounds, 14.0 * menu.scale) > 0.0 {
            if wparam as UINT == WM_RBUTTONDOWN {
                RBUTTON_DISMISS.set(Some((Instant::now(), point)));
            }
            // Close on the tray thread without swallowing the underlying click
            unsafe { PostMessageW(menu.hwnd, DISMISS, WPARAM::from(menu.generation), 0) };
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn foreground_changed(
    _hook: HWINEVENTHOOK,
    event: DWORD,
    hwnd: HWND,
    _id_object: LONG,
    _id_child: LONG,
    _event_thread: DWORD,
    _event_time: DWORD,
) {
    if (event == EVENT_SYSTEM_FOREGROUND || event == EVENT_SYSTEM_CAPTURESTART)
        && let Some(menu) = OPEN.with_borrow(Clone::clone)
        && hwnd != menu.hwnd
    {
        unsafe { PostMessageW(menu.hwnd, DISMISS, WPARAM::from(menu.generation), 0) };
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCDESTROY && WINDOW.get() == hwnd {
        WINDOW.set(null_mut());
        if let Some(menu) = OPEN.with_borrow_mut(Option::take) {
            menu.release_input();
        }
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    if let Some(menu) = OPEN
        .with_borrow(Clone::clone)
        .filter(|menu| menu.hwnd == hwnd)
    {
        match msg {
            DISMISS | WM_HOTKEY if wparam == WPARAM::from(menu.generation) => dismiss(),
            WM_MOUSEMOVE => {
                menu.select(menu.hit(lparam));
                let mut tracking = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                unsafe { TrackMouseEvent(&mut tracking) };
            }
            WM_MOUSELEAVE => {
                menu.pressed.set(None);
                menu.select(None);
            }
            WM_LBUTTONDOWN => {
                menu.pressed.set(menu.hit(lparam));
            }
            WM_LBUTTONUP => {
                if let Some(row) = menu
                    .pressed
                    .take()
                    .filter(|&row| menu.hit(lparam) == Some(row))
                {
                    activate(row);
                }
            }
            WM_KEYDOWN => match wparam as i32 {
                VK_ESCAPE => dismiss(),
                VK_LWIN | VK_RWIN => {
                    dismiss();
                    return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
                }
                VK_UP => menu.select(Some(menu.hover.get().map_or(1, |row| 1 - row))),
                VK_DOWN => menu.select(Some(menu.hover.get().map_or(0, |row| 1 - row))),
                VK_RETURN | VK_SPACE => {
                    if let Some(row) = menu.hover.get() {
                        activate(row);
                    }
                }
                _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
            },
            // Dismiss on system keys (Alt/Alt+Shift/Alt+Tab), language switch, or system commands without blocking them.
            WM_SYSKEYDOWN | WM_SYSCOMMAND | WM_INPUTLANGCHANGE => {
                dismiss();
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
            WM_ACTIVATE if wparam & 0xffff == WA_INACTIVE as usize => dismiss(),
            WM_ACTIVATEAPP if wparam == 0 => dismiss(),
            WM_CAPTURECHANGED if lparam as HWND != hwnd => dismiss(),
            WM_KILLFOCUS | WM_CANCELMODE | WM_DISPLAYCHANGE | WM_DPICHANGED | WM_CLOSE => dismiss(),
            _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
        return 0;
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn activate(row: usize) {
    dismiss();
    emit_tray_action(if row == 0 {
        TrayAction::Restore
    } else {
        TrayAction::Exit
    });
}

struct Menu {
    hwnd: HWND,
    origin: POINT,
    bounds: RECT,
    scale: f32,
    generation: u16,
    frame: RefCell<Dib>,
    backdrop: Option<RgbImage>,
    glyphs: Vec<u8>,
    visual: Visual,
    hover: Cell<Option<usize>>,
    pressed: Cell<Option<usize>>,
    mouse_hook: Cell<HHOOK>,
    foreground_hook: Cell<HWINEVENTHOOK>,
    escape_registered: Cell<bool>,
}

impl Menu {
    fn new(hwnd: HWND, bounds: RECT, scale: f32, visual: Visual) -> Option<Self> {
        let width = bounds.right - bounds.left;
        let height = bounds.bottom - bounds.top;
        let origin = POINT {
            x: bounds.left,
            y: bounds.top,
        };
        let mut frame = Dib::new(width, height)?;
        let backdrop = capture_glass(&mut frame, origin, scale);
        let glyphs = render_labels(&mut frame, scale)?;
        let generation = GENERATION.get() % 0xBFFF + 1;
        GENERATION.set(generation);

        Some(Self {
            hwnd,
            origin,
            bounds: RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            },
            scale,
            generation,
            frame: RefCell::new(frame),
            backdrop,
            glyphs,
            visual,
            hover: Cell::new(None),
            pressed: Cell::new(None),
            mouse_hook: Cell::new(null_mut()),
            foreground_hook: Cell::new(null_mut()),
            escape_registered: Cell::new(false),
        })
    }

    fn release_input(&self) {
        let hook = self.mouse_hook.replace(null_mut());
        if !hook.is_null() {
            unsafe { UnhookWindowsHookEx(hook) };
        }
        let fg_hook = self.foreground_hook.replace(null_mut());
        if !fg_hook.is_null() {
            unsafe { UnhookWinEvent(fg_hook) };
        }
        if self.escape_registered.replace(false) {
            unsafe { UnregisterHotKey(self.hwnd, i32::from(self.generation)) };
        }
    }

    fn hit(&self, lparam: LPARAM) -> Option<usize> {
        let x = lparam as i16 as f32;
        let y = (lparam >> 16) as i16 as f32;
        (0..LABELS.len()).find(|&row| {
            let bounds = row_rect(self.bounds.right, self.bounds.bottom, self.scale, row);
            rounded_distance(x + 0.5, y + 0.5, bounds, 9.0 * self.scale) <= 0.0
        })
    }

    fn select(&self, hover: Option<usize>) {
        if self.hover.replace(hover) != hover && !self.paint() {
            logging!("tray", @WARN "Could not repaint the tray popup");
            dismiss();
        }
    }

    fn paint(&self) -> bool {
        let Ok(mut frame) = self.frame.try_borrow_mut() else {
            return true;
        };
        let (width, height) = (frame.width, frame.height);
        let scale = self.scale;
        let tint = mix(self.visual.night, self.visual.glass, 0.66);
        let rim = self.visual.rim;
        let hovered = self
            .hover
            .get()
            .map(|row| row_rect(width, height, scale, row));
        let opacity = if self.backdrop.is_some() { 1.0 } else { 0.98 };

        for (index, pixel) in frame.pixels().chunks_exact_mut(4).enumerate() {
            let x = index % width as usize;
            let y = index / width as usize;
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let distance = rounded_distance(px, py, self.bounds, 14.0 * scale);
            let coverage = (0.5 - distance).clamp(0.0, 1.0) * opacity;
            if coverage <= 0.0 {
                pixel.fill(0);
                continue;
            }
            let bevel = (1.0 + distance / (7.0 * scale)).clamp(0.0, 1.0);
            let mut color = tint;
            if let Some(backdrop) = &self.backdrop {
                let refraction = bevel * bevel * 0.07;
                let lens_x = px + (width as f32 * 0.5 - px) * refraction;
                let lens_y = py + (height as f32 * 0.5 - py) * refraction;
                let [b, g, r] = sample(backdrop, lens_x, lens_y, width, height);
                color = mix(tint, Color::from_rgb8(r, g, b), 0.10);
            }
            let top_light = 1.0 - py / height as f32;
            let edge = (1.0 + distance / (1.5 * scale)).clamp(0.0, 1.0);
            color = mix(color, rim, edge * (0.26 + top_light * 0.28) + bevel * 0.08);
            let text = if y < height as usize / 2 {
                TEXT_PRIMARY
            } else {
                mix(DANGER, TEXT_PRIMARY, 0.16)
            };
            if let Some(bounds) = hovered {
                let d = rounded_distance(px, py, bounds, 9.0 * scale);
                let accent = if bounds.top < height / 2 {
                    self.visual.accent
                } else {
                    text
                };
                let stroke = (1.0 - (d + 0.5 * scale).abs() / (1.2 * scale)).clamp(0.0, 1.0);
                color = mix(color, accent, 0.88 * stroke);
            }
            color = mix(color, text, self.glyphs[index] as f32 / 255.0);
            pixel.copy_from_slice(&[
                (color.b * coverage * 255.0).round() as u8,
                (color.g * coverage * 255.0).round() as u8,
                (color.r * coverage * 255.0).round() as u8,
                (coverage * 255.0).round() as u8,
            ]);
        }

        let mut origin = self.origin;
        let mut size = SIZE {
            cx: width,
            cy: height,
        };
        let mut source = POINT { x: 0, y: 0 };
        let mut blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                &mut origin,
                &mut size,
                frame.dc,
                &mut source,
                0,
                &mut blend,
                ULW_ALPHA,
            ) != 0
        }
    }
}

fn row_rect(width: i32, height: i32, scale: f32, row: usize) -> RECT {
    let pad = (8.0 * scale).round() as i32;
    let gap = (3.0 * scale).round() as i32;
    let middle = height / 2;
    let (top, bottom) = if row == 0 {
        (pad, middle - gap)
    } else {
        (middle + gap, height - pad)
    };
    RECT {
        left: pad,
        top,
        right: width - pad,
        bottom,
    }
}

fn rounded_distance(x: f32, y: f32, area: RECT, radius: f32) -> f32 {
    let half_width = (area.right - area.left) as f32 * 0.5;
    let half_height = (area.bottom - area.top) as f32 * 0.5;
    let qx = (x - area.left as f32 - half_width).abs() - half_width + radius;
    let qy = (y - area.top as f32 - half_height).abs() - half_height + radius;
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius
}

struct Dib {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    data: *mut u8,
    width: i32,
    height: i32,
}

impl Dib {
    fn new(width: i32, height: i32) -> Option<Self> {
        let dc = unsafe { CreateCompatibleDC(null_mut()) };
        if dc.is_null() {
            return None;
        }
        let mut info: BITMAPINFO = unsafe { zeroed() };
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = -height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut data = null_mut();
        let bitmap =
            unsafe { CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut data, null_mut(), 0) };
        if bitmap.is_null() || data.is_null() {
            unsafe {
                if !bitmap.is_null() {
                    DeleteObject(bitmap.cast());
                }
                DeleteDC(dc);
            }
            return None;
        }
        let previous = unsafe { SelectObject(dc, bitmap.cast()) };
        if previous.is_null() {
            unsafe {
                DeleteObject(bitmap.cast());
                DeleteDC(dc);
            }
            return None;
        }
        let data = data.cast::<u8>();
        unsafe { data.write_bytes(0, (width * height * 4) as usize) };
        Some(Self {
            dc,
            bitmap,
            previous,
            data,
            width,
            height,
        })
    }

    fn pixels(&mut self) -> &mut [u8] {
        unsafe {
            std::slice::from_raw_parts_mut(self.data, (self.width * self.height * 4) as usize)
        }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            DeleteObject(self.bitmap.cast());
            DeleteDC(self.dc);
        }
    }
}

fn capture_glass(frame: &mut Dib, origin: POINT, scale: f32) -> Option<RgbImage> {
    let desktop = unsafe { GetDC(null_mut()) };
    if desktop.is_null() {
        return None;
    }
    let (width, height) = (frame.width, frame.height);
    let copied = unsafe {
        let ok = BitBlt(
            frame.dc,
            0,
            0,
            width,
            height,
            desktop,
            origin.x,
            origin.y,
            SRCCOPY | CAPTUREBLT,
        );
        GdiFlush();
        ReleaseDC(null_mut(), desktop);
        ok != 0
    };
    if !copied {
        return None;
    }
    // Sample only the menu rect before showing the popup
    let pixels = frame
        .pixels()
        .chunks_exact(4)
        .flat_map(|p| [p[0], p[1], p[2]])
        .collect();
    let source = RgbImage::from_raw(width as u32, height as u32, pixels)?;
    let small = imageops::resize(
        &source,
        (width as u32).div_ceil(4),
        (height as u32).div_ceil(4),
        imageops::FilterType::Triangle,
    );
    let blurred = imageops::blur(&small, 2.45 * scale);
    Some(imageops::resize(
        &blurred,
        width as u32,
        height as u32,
        imageops::FilterType::Triangle,
    ))
}

fn sample(image: &RgbImage, x: f32, y: f32, width: i32, height: i32) -> [u8; 3] {
    image
        .get_pixel(
            (x as i32).clamp(0, width - 1) as u32,
            (y as i32).clamp(0, height - 1) as u32,
        )
        .0
}

fn render_labels(frame: &mut Dib, scale: f32) -> Option<Vec<u8>> {
    frame.pixels().fill(0);
    let face: Vec<u16> = "Microsoft YaHei UI".encode_utf16().chain([0]).collect();
    let font = unsafe {
        CreateFontW(
            -(14.0 * scale).round() as i32,
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            DEFAULT_PITCH,
            face.as_ptr(),
        )
    };
    if font.is_null() {
        return None;
    }
    let previous = unsafe { SelectObject(frame.dc, font.cast()) };
    let drawn = if previous.is_null() {
        false
    } else {
        unsafe {
            SetBkMode(frame.dc, TRANSPARENT as i32);
            SetTextColor(frame.dc, 0x00FF_FFFF);
        }
        let ok = LABELS.iter().enumerate().all(|(row, (label, _))| {
            let mut bounds = row_rect(frame.width, frame.height, scale, row);
            bounds.left += (38.0 * scale).round() as i32;
            let text: Vec<u16> = label.encode_utf16().collect();
            unsafe {
                DrawTextW(
                    frame.dc,
                    text.as_ptr(),
                    text.len() as i32,
                    &mut bounds,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                ) != 0
            }
        });
        unsafe {
            GdiFlush();
            SelectObject(frame.dc, previous);
        }
        ok
    };
    unsafe { DeleteObject(font.cast()) };
    if !drawn {
        return None;
    }
    let mut glyphs: Vec<_> = frame
        .pixels()
        .chunks_exact(4)
        .map(|pixel| pixel[0])
        .collect();
    let size = (20.0 * scale).round() as u32;
    for (row, (_, kind)) in LABELS.into_iter().enumerate() {
        let Handle::Rgba {
            width,
            height,
            pixels,
            ..
        } = icon_handle(kind, Color::WHITE)
        else {
            continue;
        };
        let alpha = pixels.chunks_exact(4).map(|pixel| pixel[3]).collect();
        let icon = GrayImage::from_raw(width, height, alpha)?;
        let icon = imageops::resize(&icon, size, size, imageops::FilterType::Triangle);
        let bounds = row_rect(frame.width, frame.height, scale, row);
        let x = (bounds.left + (10.0 * scale).round() as i32) as usize;
        let y = ((bounds.top + bounds.bottom - size as i32) / 2) as usize;
        for (dy, pixels) in icon.as_raw().chunks_exact(size as usize).enumerate() {
            let start = (y + dy) * frame.width as usize + x;
            glyphs[start..start + size as usize].copy_from_slice(pixels);
        }
    }
    Some(glyphs)
}
