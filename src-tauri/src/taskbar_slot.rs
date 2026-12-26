//! The docked strip's place among other taskbar widgets, following the Taskbar Widgets
//! protocol (https://github.com/Tsprnay/taskbar-widgets-protocol). Only until the user
//! drags the strip along the taskbar: from then on their own position counts.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

/// Why the docked strip isn't shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub enum Hidden {
    /// The other widgets take all the room on the taskbar.
    NoRoom,
    /// Hidden by the user in the shared settings.
    ByUser,
}

impl Hidden {
    /// The name the UI knows it by.
    pub fn key(self) -> &'static str {
        match self {
            Hidden::NoRoom => "noRoom",
            Hidden::ByUser => "byUser",
        }
    }
}

/// Where the docked strip goes while the user has not placed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub enum Spot {
    /// No other widget to share with: the usual distance from the right end.
    Default,
    /// Right edge, in physical screen px.
    RightEdge(i32),
    Hidden(Hidden),
}

impl Spot {
    pub fn hidden(self) -> Option<Hidden> {
        match self {
            Spot::Hidden(why) => Some(why),
            _ => None,
        }
    }
}

static SPOT: Mutex<Spot> = Mutex::new(Spot::Default);
/// Width of the docked strip in logical px, 0 until it is laid out.
static WIDTH: AtomicU32 = AtomicU32::new(0);

pub fn spot() -> Spot {
    *crate::state::lock(&SPOT)
}

pub fn set_width(w: f64) {
    WIDTH.store(w.round() as u32, Ordering::Relaxed);
}

#[cfg(target_os = "windows")]
pub use worker::{spawn, stop};

#[cfg(target_os = "windows")]
mod worker {
    use super::{spot, Hidden, Spot, SPOT, WIDTH};
    use crate::menu::refresh_tray;
    use crate::state::{lock, AppState};
    use crate::windows::{ensure_shown, layout_widget, DASHBOARD, WIDGET};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use taskbar_widgets::{layout::MAX_WIDTH, Layout, Measurer, Place, Slot, Taskbar, Widget};
    use tauri::{AppHandle, Emitter, Manager};

    const ID: &str = "cheapbutsimilar.agent-meter";
    /// The app buttons change without notice, so look again this often.
    const REFRESH: Duration = Duration::from_secs(1);
    /// How soon a new strip width, a moved tray, another DPI or quitting is noticed.
    const TICK: Duration = Duration::from_millis(200);

    static STOP: AtomicBool = AtomicBool::new(false);
    static STOPPED: Mutex<Option<Receiver<()>>> = Mutex::new(None);

    /// A thread of its own: measuring the taskbar waits for Explorer.
    pub fn spawn(app: AppHandle) {
        let (tx, rx) = channel();
        *lock(&STOPPED) = Some(rx);
        let _ = std::thread::Builder::new()
            .name("taskbar-slot".into())
            .spawn(move || run(&app, tx));
    }

    /// Take the strip off the shared list before the app exits.
    pub fn stop() {
        STOP.store(true, Ordering::Relaxed);
        if let Some(rx) = lock(&STOPPED).take() {
            let _ = rx.recv_timeout(Duration::from_millis(500));
        }
    }

    fn run(app: &AppHandle, stopped: Sender<()>) {
        let mut shared: Option<(Widget, String)> = None;
        let mut measurer = Measurer::default();
        while !STOP.load(Ordering::Relaxed) {
            let width = WIDTH.load(Ordering::Relaxed);
            let Some(bar) = wanted(app, width).then(Taskbar::main).flatten() else {
                shared = None;
                move_to(app, Spot::Default);
                std::thread::sleep(TICK);
                continue;
            };
            let monitor = bar.monitor();
            // registered again when the taskbar moves to another monitor
            if shared.as_ref().is_some_and(|(_, m)| m != monitor) {
                if let Some((w, old)) = shared.take() {
                    let _ = w.remove_monitor(&old);
                }
            }
            if shared.is_none() {
                shared = Widget::register(ID).ok().map(|w| (w, monitor.to_string()));
            }
            let Some((widget, _)) = &shared else {
                std::thread::sleep(REFRESH);
                continue;
            };
            // the strip has one width, it can't be squeezed
            let _ = widget.set_width(monitor, width, width);
            let edge = (bar.dpi(), bar.tray_left());
            let snapshot = widget.snapshot();
            let layout = snapshot.layout(monitor);
            let mut tray = bar.tray_left();
            if layout.is_leader(ID) || tray.is_none() {
                if let Some(m) = measurer.update(&bar, &snapshot) {
                    tray = Some(m.tray_left);
                    if layout.is_leader(ID) {
                        let _ = widget.set_space(monitor, m.space, m.reserved);
                    }
                }
            }
            if let Some(tray) = tray {
                move_to(app, choose(&layout, |slot| bar.rect(tray, slot).right));
            }
            let since = Instant::now();
            while !widget.wait(&snapshot, TICK)
                && since.elapsed() < REFRESH
                && WIDTH.load(Ordering::Relaxed) == width
                && (bar.dpi(), bar.tray_left()) == edge
                && !STOP.load(Ordering::Relaxed)
            {}
        }
        drop(shared);
        let _ = stopped.send(());
    }

    /// The strip is docked where the app put it, and no wider than the protocol allows.
    fn wanted(app: &AppHandle, width: u32) -> bool {
        let s = app.state::<AppState>().settings();
        s.widget_visible
            && s.is_docked()
            && s.taskbar_offset.is_none()
            && (1..=MAX_WIDTH).contains(&width)
    }

    pub(super) fn choose(layout: &Layout, right: impl Fn(&Slot) -> i32) -> Spot {
        let listed = layout.live.iter().any(|id| id == ID);
        if listed && layout.live.len() == 1 {
            return Spot::Default;
        }
        match layout.place(ID) {
            Place::Unknown => Spot::Default,
            Place::Hidden if listed => Spot::Hidden(Hidden::NoRoom),
            Place::Hidden => Spot::Hidden(Hidden::ByUser),
            Place::At(slot) => Spot::RightEdge(right(&slot)),
        }
    }

    fn move_to(app: &AppHandle, to: Spot) {
        let was = spot();
        if was == to || lock(&app.state::<AppState>().drag).is_some() {
            return;
        }
        *lock(&SPOT) = to;
        layout_widget(app, None);
        if was.hidden().is_some() && to.hidden().is_none() {
            if let Some(win) = app.get_webview_window(WIDGET) {
                ensure_shown(&win);
            }
        }
        if was.hidden() != to.hidden() {
            refresh_tray(app);
            let why = to.hidden().map(Hidden::key);
            let _ = app.emit_to(
                DASHBOARD,
                "event",
                serde_json::json!({ "type": "stripHidden", "why": why }),
            );
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::{worker::choose, Hidden, Spot};
    use taskbar_widgets::{Layout, Slot};

    const ME: &str = "cheapbutsimilar.agent-meter";

    fn layout(live: &[&str], slots: Option<&[(&str, u32)]>) -> Layout {
        Layout {
            live: live.iter().map(|s| s.to_string()).collect(),
            slots: slots.map(|s| {
                s.iter()
                    .map(|(id, offset)| Slot {
                        id: id.to_string(),
                        offset: *offset,
                        width: 200,
                    })
                    .collect()
            }),
            ..Layout::default()
        }
    }

    fn at(l: &Layout) -> Spot {
        choose(l, |s| 1000 - s.offset as i32)
    }

    #[test]
    fn alone_keeps_the_usual_place() {
        assert_eq!(at(&layout(&[ME], Some(&[(ME, 4)]))), Spot::Default);
        assert_eq!(at(&layout(&[ME], Some(&[]))), Spot::Default);
    }

    #[test]
    fn shares_with_others() {
        let both = [ME, "other.widget"];
        // nobody has measured the taskbar yet
        assert_eq!(at(&layout(&both, None)), Spot::Default);
        let slots = [("other.widget", 4), (ME, 208)];
        assert_eq!(at(&layout(&both, Some(&slots))), Spot::RightEdge(792));
        // no room for it
        assert_eq!(
            at(&layout(&both, Some(&slots[..1]))),
            Spot::Hidden(Hidden::NoRoom)
        );
        // hidden by the user: not among the live ones
        assert_eq!(
            at(&layout(&["other.widget"], Some(&slots[..1]))),
            Spot::Hidden(Hidden::ByUser)
        );
        assert_eq!(at(&layout(&[], Some(&[]))), Spot::Hidden(Hidden::ByUser));
    }
}
