//! Window mode (`docs/windows.md`): one macOS window per Android task.
//!
//! The display is the Mac's main screen ([`aim_host_display::windows`]),
//! and the guest's task bridge reports the freeform tasks on it. Each gets
//! an `NSWindow` exactly over its content, whose layer shows that part of
//! every presented frame, one pixel per pixel, drawn from the task's own
//! layers (`docs/layers.md`). Window and task follow each other:
//!
//! - moving the window moves the task, resizing it resizes the task once
//!   the live resize ends, and the window takes the bounds the task got;
//! - the key window's task is the focused one, and a task Android brings to
//!   the front brings its window;
//! - a minimized window's task goes behind the visible windows' tasks, so
//!   the display's stacking stays the screen's, and a task Android moves to
//!   the back (Back on its root activity) minimizes its window;
//! - an app that goes home (a HOME intent) hides, as with Cmd+H;
//! - an app its shim launches shows a splash, its icon on its splash
//!   screen's background (else the window background), at once and until
//!   Android reports its first frame.
//! - closing the window removes the task, and a removed task's window
//!   closes;
//! - an orientation an activity asks for turns the window to landscape or
//!   portrait proportions around its centre, within the screen, and a
//!   request for none turns it back to the user's size;
//! - a task in picture-in-picture floats above the other windows, on every
//!   space, keeping its proportions;
//! - a fullscreen task's window is in the Mac's full screen, a space of its
//!   own, with AppKit's animation, and leaves it when the task does or
//!   before it minimizes; the user's full screen (the green button,
//!   Ctrl-Cmd-F) asks the task for fullscreen or freeform.
//!
//! A press in a window whose task is not the top one focuses the task first
//! and holds the touch until Android reports the task in front (or
//! [`HOLD_MS`] pass), so it lands on that task and not on one above it.
//!
//! The window chrome is the Mac's, with no button of Android's: the first
//! window says once how to go back ([`back_hint`]), until dismissed.
//!
//! The same windows run in the display server and in a window host, an
//! app's shim (`shim.rs`): the server hands each task to the host of its
//! activity or package ([`crate::hosts::for_task`]) and shows the tasks no
//! host takes. A host
//! sends its requests and input through the server, which alone knows
//! which task is in front.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aim_host_display::input::translate::Phase;
use aim_host_display::windows::{Frame, FullScreen, Screen, fit, turn, view_to_display};
use aim_hostcall::display::{Window as Record, orientation, window, windowing_mode};

use crate::hosts::Host;
use crate::metal::{Show, Target};
use crate::objc::{
    CGPoint, CGRect, CGSize, Id, Sel, class, class_addMethod, nsstring, on_main, on_main_after,
    release, sel, text,
};
use crate::window::{NS_BACKING_STORE_BUFFERED, NS_WINDOW_STYLE};

mod create;
mod events;
mod placement;
mod splash;

use create::{create, float, full_screen, task};
#[cfg(test)]
use events::pip_to_expand;
pub use events::{did_activate, did_hide, focus, restack};
use events::{
    did_become_key, did_change_occlusion, did_deminiaturize, did_end_live_resize,
    did_enter_full_screen, did_exit_full_screen, did_fail_to_enter_full_screen,
    did_fail_to_exit_full_screen, did_miniaturize, did_move, did_resize, should_close, should_zoom,
    will_enter_full_screen, will_exit_full_screen,
};
use placement::{close_window, front, orient, remove, restore};
pub use splash::splash;
use splash::{dismiss_hint, drawn};

/// The longest a press waits for its task to come to the front.
const HOLD_MS: u64 = 250;
/// How long after the user moved or resized a window Android's bounds for
/// it are taken as answers to that, not as moves of Android's own.
const SETTLE_MS: u64 = 500;
/// `NSWindowCollectionBehaviorFullScreenNone`: the green button zooms.
const FULL_SCREEN_NONE: usize = 1 << 9;
/// `NSWindowCollectionBehaviorFullScreenPrimary`: it takes the full screen.
const FULL_SCREEN_PRIMARY: usize = 1 << 7;
/// `NSWindowCollectionBehaviorCanJoinAllSpaces`.
const ALL_SPACES: usize = 1 << 0;
/// `NSFloatingWindowLevel` and `NSNormalWindowLevel`.
const FLOATING_LEVEL: isize = 3;
const NORMAL_LEVEL: isize = 0;
/// `NSWindowOcclusionStateVisible`.
const OCCLUSION_VISIBLE: usize = 1 << 1;
/// `NSViewWidthSizable | NSViewHeightSizable`.
const SIZABLE: usize = 2 | 16;
/// `NSViewMinXMargin | NSViewMaxXMargin | NSViewMaxYMargin`: stays at the
/// bottom center.
const BOTTOM_CENTER: usize = 1 | 4 | 32;
/// Where the dismissed back hint is remembered: the `dev.aim` defaults.
const DEFAULTS: &str = "dev.aim";
const HINT_DISMISSED: &str = "BackHintDismissed";
// NSVisualEffectView's material, blending mode and state.
const HUD_MATERIAL: isize = 13;
const WITHIN_WINDOW: isize = 1;
const ACTIVE: isize = 1;
const HINT: &str = "Swipe with two fingers or press \u{2318}[ to go back";
/// A splash window's content before the task has bounds, in points:
/// Android's default size of a freeform task (`LaunchParamsUtil`, 412 x
/// 732 dp), as on a 2x screen.
const SPLASH: CGSize = CGSize {
    width: 412.0,
    height: 732.0,
};
/// The app icon's size on a splash, in points.
const SPLASH_ICON: f64 = 128.0;
/// `NSViewMinXMargin | NSViewMaxXMargin | NSViewMinYMargin |
/// NSViewMaxYMargin`: stays centered.
const CENTERED: usize = 1 | 4 | 8 | 32;

struct TaskWindow {
    window: Id,
    layer: Id,
    view: Id,
    /// The task's bounds, in display pixels.
    bounds: [i32; 4],
    visible: bool,
    closed: bool,
    /// When the user last moved or resized the window.
    moved: Option<Instant>,
    /// The content's size (points) the user gave the window, while it is
    /// turned for an orientation an activity asked for.
    user: Option<CGSize>,
    full_screen: FullScreen,
    /// Minimized as its app went home (`HIDE`, in the server): back from
    /// the Dock, it brings the app's other such windows back, as the guest
    /// brings back all of the app's tasks.
    app_hidden: bool,
}

/// Touches held for a task to come to the front.
struct Held {
    task: i32,
    generation: u64,
    touches: Vec<(Phase, f64, f64, [i32; 4], i64)>,
}

/// What the bridge said of a task.
#[derive(Clone, Default)]
struct Info {
    package: String,
    /// The activity it was started with, `package/class`.
    activity: String,
    title: String,
    primary_color: u32,
    background_color: u32,
    /// Its bounds, once it has a window.
    bounds: Option<[i32; 4]>,
    /// Its windowing mode, with its bounds.
    windowing_mode: i32,
    /// The window host that shows it (in the server).
    host: Option<Arc<Host>>,
    /// Its window asked to close it.
    closing: bool,
    /// The orientation an activity of it asked for.
    orientation: u32,
    /// It is in picture-in-picture.
    pinned: bool,
}

impl Info {
    fn color_record(&self, task: i32) -> Record {
        Record {
            op: window::COLORS,
            task,
            primary_color: self.primary_color,
            background_color: self.background_color,
            ..Default::default()
        }
    }

    /// The window title: the task's label, else as a launcher names it:
    /// the window host's name, or (in the server) its launcher activity's
    /// or app's label from the shims; else its package.
    fn title(&self) -> String {
        if !self.title.is_empty() {
            return self.title.clone();
        }
        crate::shim::app_name()
            .or_else(|| crate::apps::title(&self.package, &self.activity))
            .unwrap_or_else(|| self.package.clone())
    }
}

struct State {
    screen: Screen,
    device: Id,
    /// The windows this process shows.
    tasks: HashMap<i32, TaskWindow>,
    infos: HashMap<i32, Info>,
    front: Option<i32>,
    /// Ordered-in AIM task windows, back to front (server only).
    order: Vec<(i32, isize)>,
    held: Option<Held>,
    generation: u64,
    /// Set while the server changes windows itself, so the delegate does
    /// not report the change back.
    applying: bool,
    /// The splash of a launch not yet drawn (in a window host).
    splash: Option<Splash>,
}

/// A launch's splash: a window of its own until the task has one, then a
/// view over the task in the task's windows.
struct Splash {
    window: Option<Id>,
    views: Vec<Id>,
}

thread_local! {
    /// Window mode's state, on the main thread.
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// The task bridge's connection, for requests (the server's).
static BRIDGE: Mutex<Option<UnixStream>> = Mutex::new(None);

/// Run `f` on the state (main thread, window mode). AppKit calls that may
/// call the delegate back must be made outside `f`.
fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.borrow_mut().as_mut().map(f))
}

/// Send `r` to the task bridge: this process's, or the server's for a
/// window host.
pub fn send(r: Record) {
    if crate::shim::is_host() {
        return crate::shim::send_window(r);
    }
    let mut bridge = BRIDGE.lock().unwrap();
    let Some(sock) = bridge.as_mut() else { return };
    // SAFETY: `Record` is plain old data.
    let bytes = unsafe {
        std::slice::from_raw_parts((&r as *const Record).cast::<u8>(), size_of::<Record>())
    };
    if let Err(e) = sock.write_all(bytes) {
        eprintln!("aim-display: task bridge: {e}");
    }
}

fn request(op: u32, task: i32, bounds: [i32; 4]) {
    send(Record {
        op,
        task,
        bounds,
        ..Default::default()
    });
}

/// Set up window mode: the display is the main screen, no window yet.
pub fn start(device: Id) -> crate::window::Window {
    let screen = send!(class(c"NSScreen"), c"mainScreen" => Id);
    let frame = send!(screen, c"frame" => CGRect);
    let screen = Screen {
        width: frame.size.width,
        height: frame.size.height,
        scale: send!(screen, c"backingScaleFactor" => f64),
    };
    let (width, height) = screen.display_size();
    let density = crate::window::device_density(screen.scale);
    STATE.with(|s| {
        *s.borrow_mut() = Some(State {
            screen,
            device,
            tasks: HashMap::new(),
            infos: HashMap::new(),
            front: None,
            order: Vec::new(),
            held: None,
            generation: 0,
            applying: false,
            splash: None,
        })
    });
    let (dpi_x, dpi_y) = crate::window::main_display_dpi();
    crate::window::Window {
        layer: None,
        width,
        height,
        dpi_x,
        dpi_y,
        density,
        number: None,
    }
}

/// Serve the task bridge's connection until it closes: its records go to
/// the main thread.
pub fn serve_bridge(sock: OwnedFd) {
    let mut sock = UnixStream::from(sock);
    match sock.try_clone() {
        Ok(writer) => *BRIDGE.lock().unwrap() = Some(writer),
        Err(_) => return,
    }
    loop {
        let mut r = Record::default();
        // SAFETY: `Record` is plain old data; every byte pattern is a value.
        let buf = unsafe {
            std::slice::from_raw_parts_mut(
                (&mut r as *mut Record).cast::<u8>(),
                size_of::<Record>(),
            )
        };
        if sock.read_exact(buf).is_err() {
            break;
        }
        on_main(move || on_bridge_record(&r));
    }
    *BRIDGE.lock().unwrap() = None;
    on_main(|| {
        let tasks: Vec<i32> = with(|s| s.infos.keys().copied().collect()).unwrap_or_default();
        for task in tasks {
            on_bridge_record(&Record {
                op: window::REMOVED,
                task,
                ..Default::default()
            });
        }
    });
}

/// Keep what `r` says of its task.
fn note(s: &mut State, r: &Record) -> Info {
    let info = s.infos.entry(r.task).or_default();
    match r.op {
        window::PACKAGE => info.package = r.text().to_string(),
        window::ACTIVITY => info.activity = r.text().to_string(),
        window::TITLE => info.title = r.text().to_string(),
        window::COLORS => {
            info.primary_color = r.primary_color;
            info.background_color = r.background_color;
        }
        window::TASK => {
            info.bounds = Some(r.bounds);
            info.windowing_mode = r.windowing_mode;
        }
        window::ORIENTATION => info.orientation = r.orientation,
        window::PINNED => info.pinned = true,
        window::UNPINNED => info.pinned = false,
        _ => {}
    }
    info.clone()
}

/// A record of the task bridge (in the server): a window host's when one
/// shows the task, else shown here.
fn on_bridge_record(r: &Record) {
    if r.op == window::DRAWN {
        // The launch a window host asked for.
        if let Some((package, _)) = r.text().split_once('/')
            && let Some(h) = crate::hosts::for_task(package, r.text())
        {
            h.send_window(r);
        } else {
            restore(r.task);
        }
        return;
    }
    with(|s| {
        note(s, r);
        if r.op == window::FRONT {
            s.front = Some(r.task);
        }
        // The desktop came to the front: no task is, and the app's window
        // back from the Dock asks for the front again.
        if r.op == window::HIDE && s.front == Some(r.task) {
            s.front = None;
        }
        if r.op == window::REORDER_TO_BACK
            && let Some(at) = s.order.iter().position(|&(task, _)| task == r.task)
        {
            let window = s.order.remove(at);
            s.order.insert(0, window);
        }
    });
    if matches!(r.op, window::PACKAGE | window::ACTIVITY) && route(r.task) {
        // The new owner got the task as it is now, this record included.
        return;
    }
    let relative = front_window();
    let host = with(|s| s.infos.get(&r.task).and_then(|i| i.host.clone())).flatten();
    match host {
        Some(h) => {
            h.send_window_relative(r, relative);
            if r.op == window::REMOVED {
                window_order(r.task, 0);
                with(|s| s.infos.remove(&r.task));
            }
            if r.op == window::FRONT {
                release_held(None);
            }
        }
        None => apply(r, relative),
    }
    publish_tasks();
}

/// The tasks' bounds and the front one, which the server gives each
/// frame's layers to (`docs/layers.md`).
fn publish_tasks() {
    let Some((tasks, front)) = with(|s| {
        let tasks = s.infos.iter().filter_map(|(&id, i)| {
            i.bounds
                .map(|bounds| aim_host_display::layers::Task { id, bounds })
        });
        (tasks.collect(), s.front)
    }) else {
        return;
    };
    if let Some(d) = crate::DISPLAY.get() {
        d.set_tasks(tasks, front);
    }
}

/// A record the server passed on (in a window host).
pub fn on_host_record(r: &Record, relative: isize) {
    if r.op == window::DRAWN {
        restore(r.task);
        return drawn();
    }
    with(|s| note(s, r));
    apply(r, relative);
}

/// Show what `r` says in this process's windows.
fn apply(r: &Record, relative: isize) {
    match r.op {
        window::TASK => task(r.task, r.bounds),
        window::PACKAGE | window::ACTIVITY | window::TITLE => {
            let shown = with(|s| {
                let w = s.tasks.get(&r.task)?.window;
                Some((w, s.infos.get(&r.task)?.title()))
            })
            .flatten();
            if let Some((w, title)) = shown {
                send!(w, c"setTitle:" => (), Id = nsstring(&title));
            }
        }
        window::FRONT => front(r.task, relative),
        window::COLORS => {
            if let Some(Some(w)) = with(|s| s.tasks.get(&r.task).map(|t| t.window)) {
                crate::titlebar::set(w, r.primary_color, r.background_color);
            }
        }
        window::ORIENTATION => orient(r.task, r.orientation),
        window::HIDE => hide(r.task),
        window::PINNED | window::UNPINNED => float(r.task),
        window::REMOVED => remove(r.task),
        window::MOVED_TO_BACK => {
            if let Some(Some(w)) = with(|s| s.tasks.get(&r.task).map(|t| t.window)) {
                minimize(w);
            }
        }
        window::REORDER_TO_BACK => {
            if let Some(Some(w)) = with(|s| s.tasks.get(&r.task).map(|t| t.window)) {
                send!(w, c"orderBack:" => (), Id = std::ptr::null_mut());
            }
        }
        op => eprintln!("aim-display: task record {op}"),
    }
}

/// Give `task` to the window host that should show it now
/// ([`crate::hosts::for_task`]), or to the server: the one that showed it
/// lets it go and the new one gets what is known of it. Whether it moved.
fn route(task: i32) -> bool {
    let Some(Some((old, new, info, front))) = with(|s| {
        let i = s.infos.get_mut(&task)?;
        let new = crate::hosts::for_task(&i.package, &i.activity);
        let same = match (&i.host, &new) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        // A window closed from its host stays closed.
        if same || i.closing {
            return None;
        }
        let old = std::mem::replace(&mut i.host, new.clone());
        Some((old, new, i.clone(), s.front == Some(task)))
    }) else {
        return false;
    };
    window_order(task, 0);
    match old {
        Some(h) => h.send_window(&Record {
            op: window::REMOVED,
            task,
            ..Default::default()
        }),
        None => close_window(task),
    }
    match new {
        Some(h) => {
            let text = |op, text: &str| Record::with_text(op, task, text);
            h.send_window(&text(window::PACKAGE, &info.package));
            h.send_window(&text(window::ACTIVITY, &info.activity));
            h.send_window(&text(window::TITLE, &info.title));
            h.send_window(&info.color_record(task));
            if let Some(bounds) = info.bounds {
                h.send_window(&Record {
                    op: window::TASK,
                    task,
                    bounds,
                    windowing_mode: info.windowing_mode,
                    ..Default::default()
                });
            }
            if info.orientation != orientation::ANY {
                h.send_window(&Record {
                    op: window::ORIENTATION,
                    task,
                    orientation: info.orientation,
                    ..Default::default()
                });
            }
            if info.pinned {
                h.send_window(&Record {
                    op: window::PINNED,
                    task,
                    ..Default::default()
                });
            }
            if front {
                h.send_window_relative(
                    &Record {
                        op: window::FRONT,
                        task,
                        ..Default::default()
                    },
                    front_window(),
                );
            }
        }
        None => {
            if let Some(b) = info.bounds {
                create(task, b);
            }
        }
    }
    true
}

/// A window host of `package` came or went (in the server): its tasks
/// move to the host that should show them now.
pub fn route_package(package: &str) {
    let tasks: Vec<i32> = with(|s| {
        s.infos
            .iter()
            .filter(|(_, i)| i.package == package)
            .map(|(&t, _)| t)
            .collect()
    })
    .unwrap_or_default();
    for task in tasks {
        route(task);
    }
}

/// A window host asked to close `task` (in the server): its window does
/// not come back here when the host goes.
pub fn closing(task: i32) {
    with(|s| {
        if let Some(i) = s.infos.get_mut(&task) {
            i.closing = true;
        }
    });
}

/// The task windows of this process, as (task, window number), for a
/// window host to report.
pub fn window_numbers() -> Vec<(i32, isize)> {
    let windows: Vec<(i32, Id)> =
        with(|s| s.tasks.iter().map(|(&t, w)| (t, w.window)).collect()).unwrap_or_default();
    windows
        .into_iter()
        .map(|(t, w)| (t, send!(w, c"windowNumber" => isize)))
        .collect()
}

/// The frontmost ordered-in AIM window, including cooperating hosts.
fn front_window() -> isize {
    with(|s| s.order.last().map_or(0, |&(_, n)| n)).unwrap_or(0)
}

/// A task window was raised, or left the screen (`number == 0`).
pub fn window_order(task: i32, number: isize) {
    if crate::shim::is_host() {
        crate::shim::window_number(task, number);
        return;
    }
    with(|s| {
        s.order.retain(|&(t, _)| t != task);
        if number > 0 {
            s.order.push((task, number));
        }
    });
}

/// Accept a window number only from the task's current host.
pub fn host_window_number(host: &Arc<Host>, task: i32, number: isize) {
    if with(|s| {
        s.infos
            .get(&task)
            .and_then(|i| i.host.as_ref())
            .is_some_and(|h| Arc::ptr_eq(h, host))
    }) == Some(true)
    {
        window_order(task, number);
    }
}

fn cg(f: Frame) -> CGRect {
    CGRect {
        x: f.x,
        y: f.y,
        size: CGSize {
            width: f.width,
            height: f.height,
        },
    }
}

fn frame(r: CGRect) -> Frame {
    Frame {
        x: r.x,
        y: r.y,
        width: r.size.width,
        height: r.size.height,
    }
}

/// The window's content, in display pixels.
fn window_content(screen: &Screen, w: Id) -> [i32; 4] {
    let f = send!(w, c"frame" => CGRect);
    screen.to_pixels(frame(
        send!(w, c"contentRectForFrameRect:" => CGRect, CGRect = f),
    ))
}

/// Present into the visible windows; show the last frame at once in
/// `changed`'s.
fn update_targets(changed: Option<i32>) {
    let Some((all, fresh)) = with(|s| {
        let mut all = Vec::new();
        let mut fresh = Vec::new();
        for (&task, t) in &s.tasks {
            if !t.visible || t.closed {
                continue;
            }
            let target = Target::showing(t.layer, Some(t.bounds), Show::Task(task));
            if changed == Some(task) {
                fresh.push(target.clone());
            }
            all.push(target);
        }
        (all, fresh)
    }) else {
        return;
    };
    if let Some(d) = crate::DISPLAY.get() {
        d.set_targets(all);
        if !fresh.is_empty() {
            d.refresh(&fresh);
        }
    }
}

/// Where view point (`x`, `y`) of `view` (`view_height` points tall) is,
/// when `view` is a task window's: the task, the display pixel, the task's
/// content and the display pixels per point.
pub fn locate(
    view: Id,
    x: f64,
    y: f64,
    view_height: f64,
) -> Option<(i32, f64, f64, [i32; 4], f64)> {
    with(|s| {
        let (&task, tw) = s.tasks.iter().find(|(_, tw)| tw.view == view)?;
        let c = tw.bounds;
        let (px, py) = view_to_display(x, y, view_height, [c[0], c[1]], s.screen.scale);
        Some((task, px, py, c, s.screen.scale))
    })
    .flatten()
}

/// Whether `view` is a task window's.
pub fn is_task_view(view: Id) -> bool {
    with(|s| s.tasks.values().any(|tw| tw.view == view)) == Some(true)
}

/// Window mode's handling of a pointer event in `view`; false when `view`
/// is not a task window's.
pub fn pointer(view: Id, phase: Phase, x: f64, y: f64, view_height: f64, t: i64) -> bool {
    let Some((task, px, py, area, _)) = locate(view, x, y, view_height) else {
        return false;
    };
    if crate::shim::is_host() {
        crate::shim::touch(task, phase, px, py, area, t);
    } else {
        touch(task, phase, px, py, area, t);
    }
    true
}

/// The windows this process shows of the app (package) of `task`.
fn app_windows(s: &State, task: i32) -> Vec<Id> {
    let Some(package) = s.infos.get(&task).map(|i| &i.package) else {
        return Vec::new();
    };
    s.tasks
        .iter()
        .filter(|(t, _)| s.infos.get(t).is_some_and(|i| i.package == *package))
        .map(|(_, tw)| tw.window)
        .collect()
}

/// Cmd+Q in the server's task window `w`: its app quits, as a window
/// host's does: every window of its package closes.
pub fn quit_app(w: Id) {
    let windows = with(|s| {
        let (&task, _) = s.tasks.iter().find(|(_, t)| t.window == w)?;
        Some(app_windows(s, task))
    })
    .flatten()
    .unwrap_or_default();
    for w in windows {
        send!(w, c"performClose:" => (), Id = std::ptr::null_mut());
    }
}

/// `task`'s app went home: a window host hides, as Cmd+H hides it, and
/// its Dock icon brings it back; the server, which shows several apps,
/// minimizes that app's windows.
fn hide(task: i32) {
    if crate::shim::is_host() {
        let app = send!(class(c"NSApplication"), c"sharedApplication" => Id);
        send!(app, c"hide:" => (), Id = std::ptr::null_mut());
        return;
    }
    let windows = with(|s| {
        // The user's minimized windows stay so.
        let windows: Vec<Id> = app_windows(s, task)
            .into_iter()
            .filter(|&w| !send!(w, c"isMiniaturized" => bool))
            .collect();
        for t in s.tasks.values_mut().filter(|t| windows.contains(&t.window)) {
            t.app_hidden = true;
        }
        windows
    });
    for w in windows.unwrap_or_default() {
        minimize(w);
    }
}

/// Minimize task window `w`, as its task went home or to the back: one in
/// the full screen leaves it first, and minimizes once out.
fn minimize(w: Id) {
    let Some(Some((task, now))) = with(|s| {
        let (&task, t) = s.tasks.iter_mut().find(|(_, t)| t.window == w)?;
        Some((task, t.full_screen.away()))
    }) else {
        return;
    };
    if now {
        send!(w, c"miniaturize:" => (), Id = std::ptr::null_mut());
    } else {
        full_screen(task);
    }
}

/// A touch at display pixel (`x`, `y`) of `task`'s window `area` (in the
/// server): held until the task is in front.
pub fn touch(task: i32, phase: Phase, x: f64, y: f64, area: [i32; 4], t: i64) {
    let now = with(|s| {
        let touch = (phase, x, y, area, t);
        if let Some(h) = &mut s.held {
            h.touches.push(touch);
            return None;
        }
        if phase == Phase::Down && s.front != Some(task) {
            s.generation += 1;
            let generation = s.generation;
            s.held = Some(Held {
                task,
                generation,
                touches: vec![touch],
            });
            request(window::FOCUS, task, [0; 4]);
            on_main_after(HOLD_MS, move || release_held(Some(generation)));
            return None;
        }
        Some(touch)
    })
    .flatten();
    if let Some((phase, x, y, area, t)) = now
        && let Some(input) = crate::input::input()
    {
        input.touch(phase, x, y, area, t);
    }
}

/// Send the held touches: when their task came to the front (`None`), or
/// when hold `generation` timed out.
fn release_held(generation: Option<u64>) {
    let Some(Some(held)) = with(|s| {
        let h = s.held.as_ref()?;
        let due = match generation {
            Some(g) => h.generation == g,
            None => s.front == Some(h.task),
        };
        if due { s.held.take() } else { None }
    }) else {
        return;
    };
    if let Some(input) = crate::input::input() {
        for (phase, px, py, area, t) in held.touches {
            input.touch(phase, px, py, area, t);
        }
    }
}

/// The task of the window posting `note`, unless the server is changing
/// windows itself.
fn task_of(note: Id) -> Option<(i32, Id)> {
    let w = send!(note, c"object" => Id);
    with(|s| {
        if s.applying {
            return None;
        }
        s.tasks
            .iter()
            .find(|(_, t)| t.window == w)
            .map(|(&task, _)| (task, w))
    })
    .flatten()
}

/// The back hint's button target, registered once.
fn hint_target() -> Id {
    static TARGET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *TARGET.get_or_init(|| {
        let cls = crate::input::subclass(
            c"NSObject",
            c"DarwinBackHint",
            &[(c"dismiss:", dismiss_hint)],
        );
        send!(cls, c"new" => Id) as usize
    }) as Id
}

/// The task windows' delegate, registered once.
fn delegate() -> Id {
    static DELEGATE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *DELEGATE.get_or_init(|| {
        let cls = crate::input::subclass(
            c"NSObject",
            c"DarwinTaskWindowDelegate",
            &[
                (c"windowDidMove:", did_move),
                (c"windowDidResize:", did_resize),
                (c"windowDidEndLiveResize:", did_end_live_resize),
                (c"windowDidBecomeKey:", did_become_key),
                (c"windowDidResignKey:", crate::input::resign_key),
                (c"windowDidMiniaturize:", did_miniaturize),
                (c"windowDidDeminiaturize:", did_deminiaturize),
                (c"windowDidChangeOcclusionState:", did_change_occlusion),
                (c"windowWillEnterFullScreen:", will_enter_full_screen),
                (c"windowDidEnterFullScreen:", did_enter_full_screen),
                (c"windowWillExitFullScreen:", will_exit_full_screen),
                (c"windowDidExitFullScreen:", did_exit_full_screen),
                (
                    c"windowDidFailToEnterFullScreen:",
                    did_fail_to_enter_full_screen,
                ),
                (
                    c"windowDidFailToExitFullScreen:",
                    did_fail_to_exit_full_screen,
                ),
            ],
        );
        // SAFETY: adds a BOOL method to the class registered above.
        unsafe {
            class_addMethod(
                cls,
                sel(c"windowShouldClose:"),
                should_close as *const c_void,
                c"B@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"windowShouldZoom:toFrame:"),
                should_zoom as *const c_void,
                c"B@:@{CGRect={CGPoint=dd}{CGSize=dd}}".as_ptr(),
            );
        }
        send!(cls, c"new" => Id) as usize
    }) as Id
}

#[cfg(test)]
mod tests;
