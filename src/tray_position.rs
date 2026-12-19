use std::ffi::OsString;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStringExt;
use std::path::Path;
use std::ptr::null_mut;

use winapi::shared::minwindef::{BOOL, LPARAM, UINT, WPARAM};
use winapi::shared::windef::{HWND, POINT, RECT, SIZE};
use winapi::um::dwmapi::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use winapi::um::handleapi::CloseHandle;
use winapi::um::processthreadsapi::OpenProcess;
use winapi::um::shellapi::{NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect};
use winapi::um::winbase::QueryFullProcessImageNameW;
use winapi::um::winnt::PROCESS_QUERY_LIMITED_INFORMATION;
use winapi::um::winuser::*;

pub(super) struct Anchor {
    pub point: POINT,
    source: &'static str,
    icon: Option<RECT>,
}

pub(super) fn anchor(
    owner: HWND,
    icon_id: UINT,
    event: UINT,
    packed: Option<WPARAM>,
) -> Option<Anchor> {
    // Sent callbacks do not have a matching `GetMessage` cursor position
    let queued = (unsafe { InSendMessageEx(null_mut()) } == ISMEX_NOSEND)
        .then(|| unpack_point(unsafe { GetMessagePos() } as WPARAM))
        .filter(|&point| on_monitor(point));
    let mut cursor = POINT { x: 0, y: 0 };
    let cursor =
        (unsafe { GetCursorPos(&mut cursor) } != 0 && on_monitor(cursor)).then_some(cursor);

    // v4 coordinates apply to mouse notifications, not `WM_CONTEXTMENU`
    let mouse_event = packed
        .filter(|_| event == WM_RBUTTONUP)
        .map(unpack_point)
        .filter(|&point| on_monitor(point))
        .filter(|point| {
            (point.x != 0 || point.y != 0)
                || queued
                    .or(cursor)
                    .is_none_or(|sample| sample.x == 0 && sample.y == 0)
        });
    let pointer = mouse_event.or(queued).or(cursor);
    if let Some(bounds) = icon_rect(owner, icon_id) {
        let monitor = unsafe { MonitorFromRect(&bounds, MONITOR_DEFAULTTONULL) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..unsafe { zeroed() }
        };
        if !monitor.is_null()
            && unsafe { GetMonitorInfoW(monitor, &mut info) } != 0
            && let Some(visible) = overlap(bounds, info.rcMonitor)
        {
            // An overflow icon can straddle the monitor edge while the shell moves it.
            let point = center(visible);
            let host = unsafe { WindowFromPoint(point) };
            let dpi = unsafe { GetDpiForWindow(host) }.max(96);
            // Ignore Explorer's icon rect when the actual trigger came from a third-party bar elsewhere.
            let tolerance = (24.0 * dpi as f32 / 96.0).round() as i32;
            if small_icon(bounds, dpi as i32)
                && pointer.is_none_or(|p| near_rect(p, bounds, tolerance))
            {
                return Some(Anchor {
                    point,
                    source: "shell icon",
                    icon: Some(bounds),
                });
            }
        }
    }

    let (point, source) = mouse_event
        .map(|point| (point, "mouse notification"))
        .or_else(|| queued.map(|point| (point, "queued cursor")))
        .or_else(|| cursor.map(|point| (point, "callback cursor")))?;
    Some(Anchor { point, source, icon: None })
}

fn unpack_point(packed: WPARAM) -> POINT {
    POINT {
        x: packed as i16 as i32,
        y: (packed >> 16) as i16 as i32,
    }
}

fn on_monitor(point: POINT) -> bool {
    !unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) }.is_null()
}

fn icon_rect(owner: HWND, icon_id: UINT) -> Option<RECT> {
    let id = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: owner,
        uID: icon_id,
        ..unsafe { zeroed() }
    };
    let mut bounds: RECT = unsafe { zeroed() };
    (unsafe { Shell_NotifyIconGetRect(&id, &mut bounds) } >= 0
        && bounds.right > bounds.left
        && bounds.bottom > bounds.top)
        .then_some(bounds)
}

#[derive(Clone, Copy, Debug)]
enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

impl Edge {
    fn order(self) -> [Self; 4] {
        use Edge::*;
        match self {
            Top => [Top, Bottom, Right, Left],
            Bottom => [Bottom, Top, Right, Left],
            Left => [Left, Right, Top, Bottom],
            Right => [Right, Left, Top, Bottom],
        }
    }
}

struct Dock {
    bounds: RECT,
    edge: Edge,
    kind: &'static str,
}

pub(super) fn place(anchor: Anchor, monitor: RECT, work: RECT, dpi: u32) -> Option<RECT> {
    let scale = dpi as f32 / 96.0;
    let gap = (ICON_GAP * scale).round() as i32;
    let work = overlap(work, monitor)?;
    let mut docks = current_docks(monitor, gap, (12.0 * scale).round() as i32);
    let point = anchor.point;
    if anchor.icon.is_none() {
        let host = unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) };
        if !host.is_null()
            && let Some(bounds) = visible_frame(host).and_then(|bounds| overlap(bounds, monitor))
            && contains(bounds, point)
            && let Some(edge) = dock_edge(bounds, monitor, gap)
            && !docks.iter().any(|dock| {
                dock.bounds.left == bounds.left
                    && dock.bounds.top == bounds.top
                    && dock.bounds.right == bounds.right
                    && dock.bounds.bottom == bounds.bottom
            })
        {
            docks.push(Dock { bounds, edge, kind: "edge bar" });
        }
    }
    let trigger = anchor.icon.unwrap_or(RECT {
        left: point.x,
        top: point.y,
        right: point.x + 1,
        bottom: point.y + 1,
    });
    let edge = docks
        .iter()
        .find(|dock| contains(dock.bounds, point))
        .or_else(|| {
            // Overflow tray icons belong to the shell taskbar on this monitor, so follow its edge consistently across all grid columns.
            anchor
                .icon
                .and_then(|_| docks.iter().find(|dock| dock.kind == "Windows taskbar"))
        })
        .map_or_else(|| preferred_edge(point, monitor, work), |dock| dock.edge);
    let size = SIZE {
        cx: (166.0 * scale).round() as i32,
        cy: (102.0 * scale).round() as i32,
    };
    let Some((popup, direction)) = compute_popup_rect(work, trigger, edge, size, gap, &docks) else {
        logging!("tray", @DEBUG
            "No popup placement for anchor=({},{}) source={} monitor={:?} work={:?} dpi={}",
            point.x, point.y, anchor.source, rect(monitor), rect(work), dpi
        );
        return None;
    };

    let dock_bounds: Vec<_> = docks
        .iter()
        .map(|dock| (dock.kind, rect(dock.bounds)))
        .collect();
    logging!("tray", @DEBUG
        "Menu anchor=({},{}) source={} icon={:?} monitor={:?} work={:?} dpi={} popup={:?} edge={:?} docks={:?}",
        point.x, point.y, anchor.source, anchor.icon.map(rect), rect(monitor), rect(work), dpi,
        rect(popup), direction, dock_bounds
    );
    Some(popup)
}

const ICON_GAP: f32 = 2.0;

fn compute_popup_rect(
    area: RECT,
    trigger: RECT,
    prefer: Edge,
    size: SIZE,
    gap: i32,
    docks: &[Dock],
) -> Option<(RECT, Edge)> {
    if size.cx > area.right - area.left || size.cy > area.bottom - area.top {
        return None;
    }
    pick_popup_rect(area, trigger, prefer, size, gap, docks)
        .or_else(|| pick_popup_rect(area, trigger, prefer, size, gap, &[]))
}

fn pick_popup_rect(
    area: RECT,
    trigger: RECT,
    prefer: Edge,
    size: SIZE,
    gap: i32,
    docks: &[Dock],
) -> Option<(RECT, Edge)> {
    let mut best = None;
    for (priority, edge) in prefer.order().into_iter().enumerate() {
        let horizontal = matches!(edge, Edge::Top | Edge::Bottom);
        let mut xs: Vec<(u8, i32)> = Vec::with_capacity(3 + docks.len() * 2);
        let mut ys: Vec<(u8, i32)> = Vec::with_capacity(3 + docks.len() * 2);

        if horizontal {
            // Prefer left-aligned expanding right; flip to right-aligned expanding left if right space is insufficient.
            if trigger.left >= area.left && trigger.left + size.cx <= area.right {
                xs.push((0, trigger.left));
            }
            if trigger.right - size.cx >= area.left && trigger.right <= area.right {
                xs.push((1, trigger.right - size.cx));
            }
            xs.push((2, trigger.left.clamp(area.left, area.right - size.cx)));
            for dock in docks {
                xs.push((3, dock.bounds.left - size.cx - gap));
                xs.push((3, dock.bounds.right + gap));
            }

            let ideal_y = match edge {
                Edge::Top => trigger.bottom + gap,
                Edge::Bottom => trigger.top - size.cy - gap,
                _ => unreachable!(),
            };
            ys.push((0, ideal_y));
            for dock in docks {
                ys.push((1, dock.bounds.top - size.cy - gap));
                ys.push((1, dock.bounds.bottom + gap));
            }
        } else {
            let ideal_x = match edge {
                Edge::Left => trigger.right + gap,
                Edge::Right => trigger.left - size.cx - gap,
                _ => unreachable!(),
            };
            xs.push((0, ideal_x));
            for dock in docks {
                xs.push((1, dock.bounds.left - size.cx - gap));
                xs.push((1, dock.bounds.right + gap));
            }

            if trigger.top >= area.top && trigger.top + size.cy <= area.bottom {
                ys.push((0, trigger.top));
            }
            if trigger.bottom - size.cy >= area.top && trigger.bottom <= area.bottom {
                ys.push((1, trigger.bottom - size.cy));
            }
            ys.push((2, trigger.top.clamp(area.top, area.bottom - size.cy)));
            for dock in docks {
                ys.push((3, dock.bounds.top - size.cy - gap));
                ys.push((3, dock.bounds.bottom + gap));
            }
        }

        for &(x_rank, x) in &xs {
            let left = x.clamp(area.left, area.right - size.cx);
            for &(y_rank, y) in &ys {
                let top = y.clamp(area.top, area.bottom - size.cy);
                let popup = RECT { left, top, right: left + size.cx, bottom: top + size.cy };
                let distance = match edge {
                    Edge::Top => popup.top - trigger.bottom,
                    Edge::Bottom => trigger.top - popup.bottom,
                    Edge::Left => popup.left - trigger.right,
                    Edge::Right => trigger.left - popup.right,
                };
                if distance < gap || docks.iter().any(|dock| overlap(popup, dock.bounds).is_some()) {
                    continue;
                }
                let (side_gap, align_rank, shift) = if horizontal {
                    (
                        (popup.left - trigger.right).max(trigger.left - popup.right),
                        x_rank,
                        (left - trigger.left).abs(),
                    )
                } else {
                    (
                        (popup.top - trigger.bottom).max(trigger.top - popup.bottom),
                        y_rank,
                        (top - trigger.top).abs(),
                    )
                };
                let separation = i64::from(distance).pow(2) + i64::from(side_gap.max(0)).pow(2);
                let score = (separation, priority, align_rank, shift);
                if best.as_ref().is_none_or(|(old_score, _, _)| score < *old_score) {
                    best = Some((score, popup, edge));
                }
            }
        }
    }
    best.map(|(_, popup, edge)| (popup, edge))
}

fn preferred_edge(point: POINT, monitor: RECT, work: RECT) -> Edge {
    let closest = |bounds: RECT| {
        [
            (point.y - bounds.top, Edge::Top),
            (bounds.bottom - 1 - point.y, Edge::Bottom),
            (point.x - bounds.left, Edge::Left),
            (bounds.right - 1 - point.x, Edge::Right),
        ]
        .into_iter()
        .min_by_key(|(distance, _)| *distance)
        .unwrap()
    };
    let (distance, edge) = closest(work);
    if distance < 0 {
        edge
    } else {
        closest(monitor).1
    }
}

fn small_icon(bounds: RECT, limit: i32) -> bool {
    let (width, height) = (bounds.right - bounds.left, bounds.bottom - bounds.top);
    (1..=limit).contains(&width) && (1..=limit).contains(&height)
}

struct DockScan {
    monitor: RECT,
    shell: u32,
    gap: i32,
    sample_step: i32,
    docks: Vec<Dock>,
}

fn current_docks(monitor: RECT, gap: i32, sample_step: i32) -> Vec<Dock> {
    let mut scan = DockScan {
        monitor,
        shell: process_id(unsafe { GetShellWindow() }),
        gap,
        sample_step,
        docks: Vec::new(),
    };
    unsafe { EnumWindows(Some(find_dock), (&mut scan as *mut DockScan) as LPARAM) };
    scan.docks.sort_by_key(|dock| {
        i64::from(dock.bounds.right - dock.bounds.left)
            * i64::from(dock.bounds.bottom - dock.bounds.top)
    });
    scan.docks
}

unsafe extern "system" fn find_dock(hwnd: HWND, data: LPARAM) -> BOOL {
    if unsafe { IsWindowVisible(hwnd) } == 0 || unsafe { IsIconic(hwnd) } != 0 {
        return 1;
    }
    let mut class = [0u16; 32];
    let len = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
    if len == 0 || len as usize == class.len() - 1 {
        return 1;
    }
    let name = String::from_utf16_lossy(&class[..len as usize]);
    let scan = unsafe { &mut *(data as *mut DockScan) };
    let kind = match name.as_str() {
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
            if scan.shell != 0 && process_id(hwnd) == scan.shell =>
        {
            "Windows taskbar"
        }
        "MyDockAPP" if is_mydockfinder(hwnd) => "MyDock",
        "MyFinderApp" if is_mydockfinder(hwnd) => "MyFinder",
        _ => return 1,
    };
    if let Some(bounds) = visible_frame(hwnd).and_then(|bounds| overlap(bounds, scan.monitor))
        && let Some(edge) = dock_edge(bounds, scan.monitor, scan.gap)
    {
        let bounds = if kind == "MyDock"
            && unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_LAYERED != 0
        {
            dock_hit_bounds(hwnd, bounds, scan.sample_step)
        } else {
            Some(bounds)
        };
        if let Some(bounds) = bounds {
            scan.docks.push(Dock { bounds, edge, kind });
        }
    }
    1
}

fn dock_hit_bounds(hwnd: HWND, frame: RECT, step: i32) -> Option<RECT> {
    // MyDock uses a full-width layered window for magnification and transparent padding.
    let mut visible: Option<RECT> = None;
    for top in (frame.top..frame.bottom).step_by(step as usize) {
        for left in (frame.left..frame.right).step_by(step as usize) {
            let cell = RECT {
                left,
                top,
                right: (left + step).min(frame.right),
                bottom: (top + step).min(frame.bottom),
            };
            let hit = unsafe { WindowFromPoint(center(cell)) };
            if hit != hwnd && (hit.is_null() || unsafe { GetAncestor(hit, GA_ROOT) } != hwnd) {
                continue;
            }
            visible = Some(visible.map_or(cell, |bounds| RECT {
                left: bounds.left.min(cell.left),
                top: bounds.top.min(cell.top),
                right: bounds.right.max(cell.right),
                bottom: bounds.bottom.max(cell.bottom),
            }));
        }
    }
    visible
}

fn is_mydockfinder(hwnd: HWND) -> bool {
    let pid = process_id(hwnd);
    if pid == 0 {
        return false;
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return false;
    }
    let mut path = [0u16; 1024];
    let mut len = path.len() as u32;
    let queried = unsafe { QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(process) };
    if queried == 0 {
        return false;
    }
    let path = OsString::from_wide(&path[..len as usize]);
    let path = Path::new(&path);
    path.file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("Dock_64.exe"))
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name.eq_ignore_ascii_case("MyDockFinder"))
}

fn process_id(hwnd: HWND) -> u32 {
    let mut pid = 0;
    if !hwnd.is_null() {
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    }
    pid
}

fn visible_frame(hwnd: HWND) -> Option<RECT> {
    let mut cloaked: u32 = 0;
    let status = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
    };
    if status == 0 && cloaked != 0 {
        return None;
    }
    let mut alpha = 255;
    let mut flags = 0;
    if unsafe { GetLayeredWindowAttributes(hwnd, null_mut(), &mut alpha, &mut flags) } != 0
        && flags & LWA_ALPHA != 0
        && alpha == 0
    {
        return None;
    }
    let mut bounds: RECT = unsafe { zeroed() };
    let status = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut bounds as *mut RECT).cast(),
            size_of::<RECT>() as u32,
        )
    };
    (status == 0 || unsafe { GetWindowRect(hwnd, &mut bounds) } != 0).then_some(bounds)
}

fn dock_edge(bounds: RECT, screen: RECT, gap: i32) -> Option<Edge> {
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    let axis = if width >= 2 * height && height * 3 <= screen.bottom - screen.top {
        [
            (bounds.top - screen.top, Edge::Top),
            (screen.bottom - bounds.bottom, Edge::Bottom),
        ]
    } else if height >= 2 * width && width * 3 <= screen.right - screen.left {
        [
            (bounds.left - screen.left, Edge::Left),
            (screen.right - bounds.right, Edge::Right),
        ]
    } else {
        return None;
    };
    let (distance, edge) = axis.into_iter().min_by_key(|(distance, _)| *distance)?;
    (distance <= width.min(height) / 2 + gap).then_some(edge)
}

fn contains(bounds: RECT, point: POINT) -> bool {
    (bounds.left..bounds.right).contains(&point.x) && (bounds.top..bounds.bottom).contains(&point.y)
}

fn near_rect(point: POINT, bounds: RECT, margin: i32) -> bool {
    point.x >= bounds.left - margin
        && point.x <= bounds.right + margin
        && point.y >= bounds.top - margin
        && point.y <= bounds.bottom + margin
}

fn center(bounds: RECT) -> POINT {
    POINT {
        x: bounds.left + (bounds.right - bounds.left) / 2,
        y: bounds.top + (bounds.bottom - bounds.top) / 2,
    }
}

fn overlap(a: RECT, b: RECT) -> Option<RECT> {
    let bounds = RECT {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    };
    (bounds.left < bounds.right && bounds.top < bounds.bottom).then_some(bounds)
}

fn rect(bounds: RECT) -> (i32, i32, i32, i32) {
    (bounds.left, bounds.top, bounds.right, bounds.bottom)
}
