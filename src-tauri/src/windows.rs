//! The widget (taskbar-docked or floating) and the dashboard window.

use crate::state::{lock, AppState};
use crate::taskbar_slot::{self, Hidden, Spot};
use crate::widgetlog;
use agentmeter_core::settings::Settings;
use tauri::{
    AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder,
};

pub const WIDGET: &str = "widget";
pub const DASHBOARD: &str = "dashboard";
pub const UPDATE: &str = "update";

/// Logical rectangle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// The primary monitor and its taskbar band (logical px). When the taskbar reserves no
/// space (auto-hide, side taskbar) the band falls back to a 44 px strip at the bottom.
pub fn screen_geometry(app: &AppHandle) -> (Rect, Rect, Rect) {
    let Ok(Some(m)) = app.primary_monitor() else {
        let mon = Rect {
            x: 0.0,
            y: 0.0,
            w: 1280.0,
            h: 720.0,
        };
        return (
            mon,
            Rect {
                y: 676.0,
                h: 44.0,
                ..mon
            },
            Rect { h: 676.0, ..mon },
        );
    };
    let s = m.scale_factor();
    let mon = Rect {
        x: m.position().x as f64 / s,
        y: m.position().y as f64 / s,
        w: m.size().width as f64 / s,
        h: m.size().height as f64 / s,
    };
    let wa = m.work_area();
    let work = Rect {
        x: wa.position.x as f64 / s,
        y: wa.position.y as f64 / s,
        w: wa.size.width as f64 / s,
        h: wa.size.height as f64 / s,
    };
    let bottom = (mon.y + mon.h) - (work.y + work.h);
    let top = work.y - mon.y;
    let band = if bottom >= 24.0 {
        Rect {
            x: mon.x,
            y: work.y + work.h,
            w: mon.w,
            h: bottom,
        }
    } else if top >= 24.0 {
        Rect {
            x: mon.x,
            y: mon.y,
            w: mon.w,
            h: top,
        }
    } else {
        Rect {
            x: mon.x,
            y: mon.y + mon.h - 44.0,
            w: mon.w,
            h: 44.0,
        }
    };
    (mon, band, work)
}

/// Desktop coordinates: physical px divided by the primary monitor's scale. One factor for
/// the whole desktop, so a spot on a second monitor with another DPI setting keeps its
/// place (per-window logical px change meaning as a window crosses monitors).
pub fn desktop_scale(app: &AppHandle) -> f64 {
    app.primary_monitor()
        .ok()
        .flatten()
        .map(|m| m.scale_factor())
        .filter(|f| *f > 0.0)
        .unwrap_or(1.0)
}

/// Every connected monitor, in desktop coordinates.
pub fn monitor_rects(app: &AppHandle) -> Vec<Rect> {
    let k = desktop_scale(app);
    app.available_monitors()
        .unwrap_or_default()
        .iter()
        .map(|m| Rect {
            x: m.position().x as f64 / k,
            y: m.position().y as f64 / k,
            w: m.size().width as f64 / k,
            h: m.size().height as f64 / k,
        })
        .collect()
}

/// Leave a window where it is as long as a grabbable part of it is on some monitor
/// (any monitor, not just the primary); otherwise pull it onto the nearest one.
pub fn keep_reachable(monitors: &[Rect], x: f64, y: f64, w: f64, h: f64) -> (f64, f64) {
    let grab = w.min(80.0);
    let on = |m: &Rect| {
        let overlap = (x + w).min(m.x + m.w) - x.max(m.x);
        overlap >= grab && y >= m.y - h + 30.0 && y <= m.y + m.h - 30.0
    };
    if monitors.is_empty() || monitors.iter().any(on) {
        return (x, y);
    }
    let (cx, cy) = (x + w / 2.0, y + h / 2.0);
    let dist = |m: &Rect| {
        let dx = (m.x - cx).max(cx - (m.x + m.w)).max(0.0);
        let dy = (m.y - cy).max(cy - (m.y + m.h)).max(0.0);
        dx * dx + dy * dy
    };
    let m = monitors
        .iter()
        .min_by(|a, b| dist(a).total_cmp(&dist(b)))
        .expect("not empty");
    (
        x.clamp(m.x - w + grab, (m.x + m.w - grab).max(m.x - w + grab)),
        y.clamp(m.y, (m.y + m.h - 40.0).max(m.y)),
    )
}

fn place(win: &WebviewWindow, k: f64, x: f64, y: f64) {
    let _ = win.set_position(PhysicalPosition::new((x * k).round(), (y * k).round()));
}

/// Default gap between the widget and the right end of the taskbar (keeps the tray icons
/// and the clock visible).
const DEFAULT_TASKBAR_OFFSET: f64 = 360.0;

fn current_size(w: &WebviewWindow) -> (f64, f64) {
    let sf = w.scale_factor().unwrap_or(1.0);
    w.inner_size()
        .map(|s| (s.width as f64 / sf, s.height as f64 / sf))
        .unwrap_or((320.0, 40.0))
}

/// Place the widget for the current mode, with the given content size (logical px).
pub fn layout_widget(app: &AppHandle, content: Option<(f64, f64)>) {
    let Some(win) = app.get_webview_window(WIDGET) else {
        return;
    };
    let s = app.state::<AppState>().settings();
    let (cw, ch) = content.unwrap_or_else(|| current_size(&win));
    let (_, band, work) = screen_geometry(app);
    let k = desktop_scale(app);
    if s.is_docked() {
        let w = cw.clamp(60.0, band.w - 40.0);
        let h = band.h;
        let offset = s
            .taskbar_offset
            .unwrap_or(DEFAULT_TASKBAR_OFFSET)
            .clamp(0.0, (band.w - w).max(0.0));
        taskbar_slot::set_width(w);
        let x = match taskbar_slot::spot() {
            Spot::RightEdge(right) if s.taskbar_offset.is_none() => right as f64 / k - w,
            _ => band.x + band.w - offset - w,
        };
        place(&win, k, x, band.y);
        let _ = win.set_size(LogicalSize::new(w, h));
    } else {
        let (w, h) = (cw.max(60.0), ch.max(30.0));
        let saved = if s.is_strip() {
            s.strip_pos
        } else {
            s.floating_pos
        };
        let (x, y) = match saved {
            Some(p) => (p.x, p.y),
            // a strip pulled out for the first time: just above the taskbar, same side
            None if s.is_strip() => {
                let offset = s.taskbar_offset.unwrap_or(DEFAULT_TASKBAR_OFFSET);
                (work.x + work.w - offset - w, work.y + work.h - h - 16.0)
            }
            None => (work.x + work.w - w - 24.0, work.y + work.h - h - 24.0),
        };
        // free to sit on any monitor; only pulled back when it would be out of reach
        // (e.g. its monitor was unplugged)
        let (x, y) = keep_reachable(&monitor_rects(app), x, y, w, h);
        place(&win, k, x, y);
        let _ = win.set_size(LogicalSize::new(w, h));
    }
    let _ = win.set_always_on_top(s.always_on_top || s.is_docked());
    #[cfg(target_os = "windows")]
    if strip_hidden(&s).is_some() {
        if let Ok(hwnd) = win.hwnd() {
            zorder::hide_on_main(hwnd.0 as isize);
        }
    }
}

pub fn create_widget(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    if let Some(w) = app.get_webview_window(WIDGET) {
        widgetlog::log("widget shown (already open)");
        let _ = w.show();
        layout_widget(app, None);
        return Ok(w);
    }
    widgetlog::log("widget created");
    let s = app.state::<AppState>().settings();
    let (_, band, _) = screen_geometry(app);
    let win = WebviewWindowBuilder::new(app, WIDGET, WebviewUrl::App("widget/index.html".into()))
        .title("AgentMeter")
        // start small: the page reports its real size right away, and GTK won't shrink a
        // window below the size it was created with
        .inner_size(120.0, if s.is_docked() { band.h } else { 40.0 })
        .position(band.x + band.w - 780.0, band.y)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .skip_taskbar(true)
        .always_on_top(true)
        .visible_on_all_workspaces(true)
        .focused(false)
        .build()?;
    win.on_window_event(|e| {
        if matches!(e, tauri::WindowEvent::Destroyed) {
            widgetlog::log("widget window destroyed");
            release_top();
        }
    });
    layout_widget(app, None);
    Ok(win)
}

pub fn hide_widget(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(WIDGET) {
        widgetlog::log("widget closed (hidden by the user)");
        // stop the z-order hook from touching a handle that is about to be freed
        release_top();
        let _ = w.close();
    }
}

pub fn open_dashboard(app: &AppHandle, page: Option<String>) {
    if let Some(w) = app.get_webview_window(DASHBOARD) {
        if let Some(p) = page {
            let _ = app.emit_to(
                DASHBOARD,
                "event",
                serde_json::json!({ "type": "navigate", "page": p }),
            );
        }
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    *lock(&app.state::<AppState>().pending_page) = page;
    let res = WebviewWindowBuilder::new(
        app,
        DASHBOARD,
        WebviewUrl::App("dashboard/index.html".into()),
    )
    .title("AgentMeter")
    .inner_size(1060.0, 720.0)
    .min_inner_size(900.0, 600.0)
    .center()
    .decorations(false)
    .shadow(true)
    .resizable(true)
    .build();
    match res {
        Ok(win) => {
            let handle = app.clone();
            win.on_window_event(move |e| {
                if matches!(e, tauri::WindowEvent::Destroyed) {
                    crate::hotkeys::resume_if_suspended(&handle);
                }
            });
        }
        Err(e) => eprintln!("[dashboard] {e}"),
    }
}

/// The "새 버전이 나왔어요" window (patch notes + 지금 업데이트 / 나중에).
/// Called from the updater thread, never from a synchronous command.
pub fn open_update(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(UPDATE) {
        let _ = w.emit(
            "event",
            serde_json::json!({ "type": "update", "update": crate::updater::status() }),
        );
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    let res = WebviewWindowBuilder::new(app, UPDATE, WebviewUrl::App("update/index.html".into()))
        .title(crate::i18n::pick(
            crate::i18n::en(app),
            "AgentMeter 업데이트",
            "AgentMeter update",
        ))
        .inner_size(440.0, 460.0)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .decorations(false)
        .shadow(true)
        .always_on_top(true)
        .center()
        .focused(true)
        .build();
    if let Err(e) = res {
        eprintln!("[update] {e}");
    }
}

pub fn close_update(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(UPDATE) {
        let _ = w.close();
    }
}

pub fn toggle_dashboard(app: &AppHandle) {
    match app.get_webview_window(DASHBOARD) {
        Some(w) if w.is_visible().unwrap_or(false) && w.is_focused().unwrap_or(false) => {
            let _ = w.close();
        }
        _ => open_dashboard(app, None),
    }
}

/// Keep the widget above other windows (and above the taskbar in taskbar mode).
/// Called from the keeper thread. On Windows the actual `SetWindowPos` runs on the main
/// thread, which owns the window (see [`zorder`]).
pub fn keep_on_top(app: &AppHandle, win: &WebviewWindow) {
    #[cfg(target_os = "windows")]
    {
        let _ = app;
        if let Ok(hwnd) = win.hwnd() {
            zorder::set_target(hwnd.0 as isize);
            zorder::raise_on_main("keeper");
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = app;
        let _ = win.set_always_on_top(true);
    }
}

/// Stop re-raising the widget (hidden, or floating without "always on top").
pub fn release_top() {
    #[cfg(target_os = "windows")]
    zorder::set_target(0);
}

/// Bring the widget back when something hid or minimized it behind our back (it should
/// only ever be hidden by closing it). Windows only: elsewhere nothing does that.
pub fn ensure_shown(win: &WebviewWindow) {
    #[cfg(target_os = "windows")]
    if let Ok(hwnd) = win.hwnd() {
        zorder::ensure_shown_on_main(hwnd.0 as isize);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = win;
}

/// Why the docked strip has to stay hidden for now, if it does (see [`taskbar_slot`]).
pub fn strip_hidden(s: &Settings) -> Option<Hidden> {
    if s.is_docked() && s.taskbar_offset.is_none() {
        taskbar_slot::spot().hidden()
    } else {
        None
    }
}

/// Whether the widget is minimized (its position is meaningless then).
pub fn is_minimized(win: &WebviewWindow) -> bool {
    win.is_minimized().unwrap_or(false)
}

/// The widget's rectangle in desktop coordinates (see [`desktop_scale`]).
pub fn widget_rect(app: &AppHandle, win: &WebviewWindow) -> Option<Rect> {
    let k = desktop_scale(app);
    let p = win.outer_position().ok()?;
    let s = win.outer_size().ok()?;
    Some(Rect {
        x: p.x as f64 / k,
        y: p.y as f64 / k,
        w: s.width as f64 / k,
        h: s.height as f64 / k,
    })
}

/// One line about the widget for the debug log: visibility, rectangle and (on Windows)
/// where it is in the Z-order relative to the taskbar.
pub fn describe(app: &AppHandle, win: &WebviewWindow) -> String {
    let s = app.state::<AppState>().settings();
    let r = widget_rect(app, win)
        .map(|r| format!("({:.0},{:.0} {:.0}x{:.0})", r.x, r.y, r.w, r.h))
        .unwrap_or_else(|| "?".into());
    let (_, band, _) = screen_geometry(app);
    #[allow(unused_mut)]
    let mut line = format!(
        "visible={} minimized={} rect={r} layout={}{} onTop={} lock={} band=({:.0},{:.0} {:.0}x{:.0}) scale={}",
        win.is_visible().unwrap_or(false),
        is_minimized(win),
        if s.is_strip() { "strip" } else { "card" },
        if s.is_docked() { "/docked" } else { "" },
        s.always_on_top,
        s.lock_position,
        band.x,
        band.y,
        band.w,
        band.h,
        desktop_scale(app),
    );
    #[cfg(target_os = "windows")]
    if s.is_docked() {
        line.push_str(&format!(" spot={:?}", taskbar_slot::spot()));
    }
    #[cfg(target_os = "windows")]
    if let Ok(hwnd) = win.hwnd() {
        line.push(' ');
        line.push_str(&zorder::snapshot(hwnd.0 as isize));
    }
    line
}

/// Window classes of the taskbar (primary and secondary monitors).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn is_taskbar_class(class: &str) -> bool {
    matches!(class, "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
}

/// Two rectangles share some area (touching edges don't count).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn overlaps(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}

/// What [`zorder::raise`] does, decided from what it saw. Kept apart from the Win32 calls
/// so it is tested on every platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub enum RaisePlan {
    /// A popup menu is open: lifting the widget would put it over the menu.
    Skip,
    /// A full-screen app fills the widget's monitor: sit just behind it.
    BehindFullscreen,
    /// `SetWindowPos(HWND_TOPMOST)`: enough when the widget is not topmost yet, or when
    /// nothing that matters is above it.
    Topmost,
    /// The widget is already topmost and the taskbar is above it anyway. Windows 11 often
    /// treats `HWND_TOPMOST` as a no-op then, so drop out of the topmost band and back in.
    Reassert,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn plan_raise(
    menu_open: bool,
    fullscreen: bool,
    topmost: bool,
    under_taskbar: bool,
) -> RaisePlan {
    if menu_open {
        RaisePlan::Skip
    } else if fullscreen {
        RaisePlan::BehindFullscreen
    } else if topmost && under_taskbar {
        RaisePlan::Reassert
    } else {
        RaisePlan::Topmost
    }
}

/// The widget is not where [`layout_widget`] would put it: outside its taskbar slot while
/// docked, or out of reach of every monitor otherwise (a display change, a resolution or
/// DPI change, or something else moving it). Then the keeper lays it out again.
pub fn misplaced(actual: Rect, docked_band: Option<Rect>, monitors: &[Rect]) -> bool {
    const SLACK: f64 = 2.0;
    match docked_band {
        Some(b) => {
            (actual.y - b.y).abs() > SLACK
                || actual.x < b.x - SLACK
                || actual.x + actual.w > b.x + b.w + SLACK
        }
        None => {
            keep_reachable(monitors, actual.x, actual.y, actual.w, actual.h) != (actual.x, actual.y)
        }
    }
}

/// Windows brings the taskbar to the front whenever another app is activated, which used to
/// cover the docked widget until the next keeper tick. A WinEvent hook on foreground changes
/// puts it back right away instead.
///
/// Every call that changes the widget's window (`SetWindowPos`, `ShowWindow`) runs on the
/// main thread, which owns the window: the hook is called there, and the keeper and the
/// delayed follow-ups hand their work over with `run_on_main_thread`.
#[cfg(target_os = "windows")]
pub mod zorder {
    use super::{is_taskbar_class, overlaps, plan_raise, RaisePlan, Rect};
    use crate::widgetlog;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;
    use tauri::AppHandle;
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowRect,
        IsIconic, IsWindow, IsWindowVisible, SetWindowPos, ShowWindow, EVENT_SYSTEM_FOREGROUND,
        EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, GWL_EXSTYLE, GW_HWNDPREV,
        HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER,
        SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
        WS_EX_TOPMOST,
    };

    static TARGET: AtomicIsize = AtomicIsize::new(0);
    static APP: OnceLock<AppHandle> = OnceLock::new();
    static FOLLOW_UP: OnceLock<Mutex<Sender<()>>> = OnceLock::new();

    /// After an activation the taskbar can lift itself again a moment later: raise once
    /// more after each of these pauses.
    const FOLLOW_UPS_MS: [u64; 3] = [40, 120, 300];

    pub fn set_target(hwnd: isize) {
        TARGET.store(hwnd, Ordering::Relaxed);
    }

    fn target() -> HWND {
        TARGET.load(Ordering::Relaxed) as HWND
    }

    const FLAGS: u32 = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER;

    unsafe fn class_of(w: HWND) -> String {
        let mut cls = [0u16; 64];
        let n = GetClassNameW(w, cls.as_mut_ptr(), cls.len() as i32).max(0) as usize;
        String::from_utf16_lossy(&cls[..n])
    }

    unsafe fn rect_of(w: HWND) -> Option<Rect> {
        let mut r: RECT = std::mem::zeroed();
        (GetWindowRect(w, &mut r) != 0).then(|| Rect {
            x: r.left as f64,
            y: r.top as f64,
            w: (r.right - r.left) as f64,
            h: (r.bottom - r.top) as f64,
        })
    }

    unsafe fn is_topmost(w: HWND) -> bool {
        (GetWindowLongW(w, GWL_EXSTYLE) as u32) & WS_EX_TOPMOST != 0
    }

    /// A visible taskbar that overlaps the widget sits above it in the Z-order. Walks up
    /// from the widget, so it only looks at the (short) part of the topmost band above it.
    unsafe fn under_taskbar(me: HWND) -> bool {
        let Some(mine) = rect_of(me) else {
            return false;
        };
        let mut w = GetWindow(me, GW_HWNDPREV);
        for _ in 0..1024 {
            if w.is_null() {
                break;
            }
            if IsWindowVisible(w) != 0
                && is_taskbar_class(&class_of(w))
                && rect_of(w).is_some_and(|r| overlaps(mine, r))
            {
                return true;
            }
            w = GetWindow(w, GW_HWNDPREV);
        }
        false
    }

    unsafe fn cloaked(w: HWND) -> u32 {
        let mut v: u32 = 0;
        DwmGetWindowAttribute(
            w,
            DWMWA_CLOAKED as _,
            &mut v as *mut u32 as *mut core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        v
    }

    /// The foreground window when it fills the monitor the widget is on (a full-screen
    /// video or game), not counting the desktop and the taskbar.
    unsafe fn fullscreen_over(me: HWND) -> Option<HWND> {
        let fg = GetForegroundWindow();
        if fg.is_null() || fg == me {
            return None;
        }
        let class = class_of(fg);
        if matches!(class.as_str(), "Progman" | "WorkerW") || is_taskbar_class(&class) {
            return None;
        }
        let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        if mon != MonitorFromWindow(me, MONITOR_DEFAULTTONEAREST) {
            return None;
        }
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let mut r: RECT = std::mem::zeroed();
        if GetMonitorInfoW(mon, &mut mi) == 0 || GetWindowRect(fg, &mut r) == 0 {
            return None;
        }
        let m = mi.rcMonitor;
        (r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom)
            .then_some(fg)
    }

    /// A context menu is open (the widget's or tray's own, or any other app's). Menus are
    /// topmost windows too: lifting the widget now would put it over the menu, which is what
    /// hid the widget's right-click menu behind the widget.
    unsafe fn menu_open() -> bool {
        // "#32768" is the window class of every popup menu
        let class: Vec<u16> = "#32768\0".encode_utf16().collect();
        let m = FindWindowW(class.as_ptr(), std::ptr::null());
        !m.is_null() && IsWindowVisible(m) != 0
    }

    /// The taskbar's window: a new handle means Explorer restarted.
    pub fn taskbar_handle() -> isize {
        let class: Vec<u16> = "Shell_TrayWnd\0".encode_utf16().collect();
        unsafe { FindWindowW(class.as_ptr(), std::ptr::null()) as isize }
    }

    /// Put the widget on top, or just behind a full-screen app (a topmost window would
    /// otherwise cover the video or game, which the taskbar itself never does).
    /// Call on the main thread.
    pub fn raise(trigger: &'static str) {
        let h = target();
        if h.is_null() {
            return;
        }
        unsafe {
            if IsWindow(h) == 0 {
                return;
            }
            let topmost = is_topmost(h);
            let under = under_taskbar(h);
            let fg = fullscreen_over(h);
            let mut plan = plan_raise(menu_open(), fg.is_some(), topmost, under);
            match (plan, fg) {
                (RaisePlan::Skip, _) => {}
                (RaisePlan::BehindFullscreen, Some(fg)) => {
                    SetWindowPos(h, HWND_NOTOPMOST, 0, 0, 0, 0, FLAGS);
                    SetWindowPos(h, fg, 0, 0, 0, 0, FLAGS);
                }
                _ => {
                    SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, FLAGS);
                    if plan == RaisePlan::Reassert || under_taskbar(h) {
                        plan = RaisePlan::Reassert;
                        reassert(h);
                    }
                }
            }
            // every activation, but the keeper and follow-ups only when they had to act
            let quiet = matches!(trigger, "keeper" | "follow-up")
                && !under
                && topmost
                && plan == RaisePlan::Topmost;
            if widgetlog::enabled() && !quiet {
                widgetlog::log(format!(
                    "raise trigger={trigger} plan={plan:?} before(topmost={topmost} underTaskbar={under}) after(topmost={} underTaskbar={})",
                    is_topmost(h),
                    under_taskbar(h),
                ));
            }
        }
    }

    /// Out of the topmost band and back in: unlike a plain `HWND_TOPMOST` on a window that
    /// already has `WS_EX_TOPMOST`, this always lands on top of the band (above the taskbar).
    unsafe fn reassert(h: HWND) {
        SetWindowPos(h, HWND_NOTOPMOST, 0, 0, 0, 0, FLAGS);
        SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, FLAGS);
        if under_taskbar(h) {
            SetWindowPos(h, HWND_TOP, 0, 0, 0, 0, FLAGS);
        }
    }

    /// [`raise`] on the main thread, from any thread.
    pub fn raise_on_main(trigger: &'static str) {
        if let Some(app) = APP.get() {
            let _ = app.run_on_main_thread(move || raise(trigger));
        }
    }

    /// Show a widget window that got hidden or minimized without us closing it.
    /// Call on the main thread.
    pub fn ensure_shown(hwnd: isize) {
        let h = hwnd as HWND;
        unsafe {
            if h.is_null() || IsWindow(h) == 0 {
                return;
            }
            let hidden = IsWindowVisible(h) == 0;
            let iconic = IsIconic(h) != 0;
            if hidden || iconic {
                ShowWindow(h, SW_SHOWNOACTIVATE);
                widgetlog::log(format!(
                    "repair: widget was hidden={hidden} minimized={iconic}; shown again (now visible={} minimized={})",
                    IsWindowVisible(h) != 0,
                    IsIconic(h) != 0
                ));
            }
        }
    }

    /// [`ensure_shown`] on the main thread, from any thread.
    pub fn ensure_shown_on_main(hwnd: isize) {
        if let Some(app) = APP.get() {
            let _ = app.run_on_main_thread(move || ensure_shown(hwnd));
        }
    }

    /// Hide the widget until [`ensure_shown`], on the main thread, from any thread.
    pub fn hide_on_main(hwnd: isize) {
        if let Some(app) = APP.get() {
            let _ = app.run_on_main_thread(move || {
                unsafe { ShowWindow(hwnd as HWND, SW_HIDE) };
            });
        }
    }

    /// Win32's view of the widget for the debug log. Read-only, any thread.
    pub fn snapshot(hwnd: isize) -> String {
        let h = hwnd as HWND;
        unsafe {
            if h.is_null() || IsWindow(h) == 0 {
                return "hwnd=gone".into();
            }
            let r = rect_of(h)
                .map(|r| format!("({:.0},{:.0} {:.0}x{:.0})", r.x, r.y, r.w, r.h))
                .unwrap_or_else(|| "?".into());
            let fg = GetForegroundWindow();
            format!(
                "win32(visible={} iconic={} cloaked={} topmost={} underTaskbar={} rect={r}) taskbar={:#x} foreground={}",
                IsWindowVisible(h) != 0,
                IsIconic(h) != 0,
                cloaked(h),
                is_topmost(h),
                under_taskbar(h),
                taskbar_handle(),
                if fg.is_null() { "-".into() } else { class_of(fg) },
            )
        }
    }

    unsafe extern "system" fn on_event(
        _hook: HWINEVENTHOOK,
        event: u32,
        _hwnd: HWND,
        _obj: i32,
        _child: i32,
        _thread: u32,
        _time: u32,
    ) {
        // out-of-context hooks are called on the thread that installed them: the main one
        raise(if event == EVENT_SYSTEM_FOREGROUND {
            "foreground"
        } else {
            "minimize/restore"
        });
        if let Some(tx) = FOLLOW_UP.get() {
            let _ = tx.lock().unwrap_or_else(|e| e.into_inner()).send(());
        }
    }

    /// One thread for the delayed raises (instead of a new thread per activation). A new
    /// activation while some are pending starts the schedule over.
    fn follow_ups(rx: Receiver<()>) {
        let mut pending = rx.recv().is_ok();
        while pending {
            pending = false;
            for ms in FOLLOW_UPS_MS {
                match rx.recv_timeout(Duration::from_millis(ms)) {
                    Ok(()) => {
                        pending = true;
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => raise_on_main("follow-up"),
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            if !pending {
                pending = rx.recv().is_ok();
            }
        }
    }

    /// Must run on a thread with a message loop (the main thread).
    pub fn install(app: &AppHandle) {
        let _ = APP.set(app.clone());
        let (tx, rx) = channel();
        if FOLLOW_UP.set(Mutex::new(tx)).is_ok() {
            let _ = std::thread::Builder::new()
                .name("zorder".into())
                .spawn(move || follow_ups(rx));
        }
        unsafe {
            for (min, max) in [
                (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
                // Win+D, "show desktop" and restoring windows reshuffle the Z-order too
                (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            ] {
                SetWinEventHook(
                    min,
                    max,
                    std::ptr::null_mut(),
                    Some(on_event),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_taskbar_class, keep_reachable, misplaced, overlaps, plan_raise, RaisePlan, Rect,
    };

    const A: Rect = Rect {
        x: 0.0,
        y: 0.0,
        w: 1920.0,
        h: 1080.0,
    };
    // second monitor to the right, taller and a bit higher
    const B: Rect = Rect {
        x: 1920.0,
        y: -200.0,
        w: 1440.0,
        h: 1440.0,
    };

    #[test]
    fn any_monitor_is_fine() {
        assert_eq!(
            keep_reachable(&[A, B], 2500.0, 600.0, 312.0, 200.0),
            (2500.0, 600.0)
        );
        // straddling the seam
        assert_eq!(
            keep_reachable(&[A, B], 1800.0, 300.0, 312.0, 200.0),
            (1800.0, 300.0)
        );
        // above the primary's top edge but inside the taller second monitor
        assert_eq!(
            keep_reachable(&[A, B], 2000.0, -150.0, 312.0, 200.0),
            (2000.0, -150.0)
        );
    }

    #[test]
    fn lost_windows_come_back_to_the_nearest_monitor() {
        // second monitor unplugged: pulled onto the primary's right edge
        let (x, y) = keep_reachable(&[A], 2500.0, 600.0, 312.0, 200.0);
        assert_eq!((x, y), (1840.0, 600.0));
        // far below everything
        let (_, y) = keep_reachable(&[A, B], 2500.0, 5000.0, 312.0, 200.0);
        assert_eq!(y, 1200.0);
    }

    // the primary's taskbar band, 48 px high
    const BAND: Rect = Rect {
        x: 0.0,
        y: 1032.0,
        w: 1920.0,
        h: 48.0,
    };

    #[test]
    fn raise_plan() {
        // topmost but the Windows 11 taskbar got above it: HWND_TOPMOST alone does nothing
        assert_eq!(plan_raise(false, false, true, true), RaisePlan::Reassert);
        // lost its topmost flag: a plain HWND_TOPMOST puts it on top of the band
        assert_eq!(plan_raise(false, false, false, true), RaisePlan::Topmost);
        assert_eq!(plan_raise(false, false, true, false), RaisePlan::Topmost);
        // a full-screen video or game wins, an open menu wins over everything
        assert_eq!(
            plan_raise(false, true, true, true),
            RaisePlan::BehindFullscreen
        );
        assert_eq!(plan_raise(true, true, true, true), RaisePlan::Skip);
    }

    #[test]
    fn taskbar_detection() {
        assert!(is_taskbar_class("Shell_TrayWnd"));
        assert!(is_taskbar_class("Shell_SecondaryTrayWnd"));
        assert!(!is_taskbar_class("Progman"));
        let widget = Rect {
            x: 1200.0,
            y: 1032.0,
            w: 300.0,
            h: 48.0,
        };
        assert!(overlaps(widget, BAND));
        // a taskbar on the second monitor does not cover it
        assert!(!overlaps(widget, Rect { x: 1920.0, ..BAND }));
        // touching edges only
        assert!(!overlaps(widget, Rect { y: 1080.0, ..BAND }));
    }

    #[test]
    fn docked_widget_out_of_its_slot() {
        let slot = Rect {
            x: 1260.0,
            y: 1032.0,
            w: 300.0,
            h: 48.0,
        };
        assert!(!misplaced(slot, Some(BAND), &[A]));
        // rounding to physical pixels at 125 %
        assert!(!misplaced(Rect { y: 1031.2, ..slot }, Some(BAND), &[A]));
        // pushed up off the taskbar, or off the right end of the screen
        assert!(misplaced(Rect { y: 900.0, ..slot }, Some(BAND), &[A]));
        assert!(misplaced(Rect { x: 1800.0, ..slot }, Some(BAND), &[A]));
        // minimized windows sit at -32000
        assert!(misplaced(
            Rect {
                x: -32000.0,
                y: -32000.0,
                ..slot
            },
            Some(BAND),
            &[A]
        ));
    }

    #[test]
    fn floating_widget_out_of_reach() {
        let card = Rect {
            x: 1500.0,
            y: 700.0,
            w: 312.0,
            h: 200.0,
        };
        assert!(!misplaced(card, None, &[A, B]));
        // its monitor was unplugged
        assert!(misplaced(Rect { x: 2500.0, ..card }, None, &[A]));
    }
}
