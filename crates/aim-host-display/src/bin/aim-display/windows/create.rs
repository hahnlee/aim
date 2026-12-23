//! Making a task's window and placing it.

use super::placement::set_bounds;
use super::splash::{back_hint, splash_view};
use super::*;

/// Place `w` so its content covers display pixels `c`.
fn place(screen: &Screen, w: Id, c: [i32; 4]) {
    let f = send!(w, c"frameRectForContentRect:" => CGRect, CGRect = cg(screen.to_frame(c)));
    send!(w, c"setFrame:display:" => (), CGRect = f, bool = true);
}

/// A task's bounds, new or changed.
pub(super) fn task(task: i32, b: [i32; 4]) {
    let Some(known) = with(|s| s.tasks.contains_key(&task)) else {
        return;
    };
    if !known {
        return create(task, b);
    }
    with(|s| {
        if let Some(t) = s.tasks.get_mut(&task) {
            t.bounds = b;
            t.full_screen.answered();
            let c = t.bounds;
            send!(t.layer, c"setDrawableSize:" => (), CGSize = CGSize {
                width: (c[2] - c[0]).max(1) as f64,
                height: (c[3] - c[1]).max(1) as f64,
            });
        }
    });
    follow(task);
    // A PiP's new aspect ratio (the app's params).
    float(task);
    full_screen(task);
    update_targets(Some(task));
}

/// Put the window where its task is, unless the user is moving or
/// resizing it: then Android's bounds answer the user's, and the window
/// follows only once the user has stopped (a minimum size Android kept).
pub(super) fn follow(task: i32) {
    let Some(Some((w, screen, c, recent))) = with(|s| {
        let t = s.tasks.get(&task)?;
        let c = t.bounds;
        let live = send!(t.window, c"inLiveResize" => bool);
        // In and around the full screen, AppKit places the window.
        let mode = s.infos.get(&task).map_or(0, |i| i.windowing_mode);
        let full = !t.full_screen.follows(mode);
        if t.closed || live || full || window_content(&s.screen, t.window) == c {
            return None;
        }
        let recent = t
            .moved
            .is_some_and(|m| m.elapsed() < Duration::from_millis(SETTLE_MS));
        s.applying |= !recent;
        Some((t.window, s.screen, c, recent))
    }) else {
        return;
    };
    if recent {
        on_main_after(SETTLE_MS, move || follow(task));
        return;
    }
    place(&screen, w, c);
    with(|s| s.applying = false);
}

/// A new task window over the task's content.
pub(super) fn create(task: i32, b: [i32; 4]) {
    let Some((screen, device, info)) = with(|s| {
        s.applying = true;
        let info = s.infos.get(&task).cloned().unwrap_or_default();
        (s.screen, s.device, info)
    }) else {
        return;
    };
    let c = b;
    // A fullscreen task's window goes into the full screen from where a
    // new freeform task opens, and AppKit puts it back there when it
    // leaves.
    let full = info.windowing_mode == windowing_mode::FULLSCREEN;
    let f = if full {
        freeform_frame()
    } else {
        screen.to_frame(c)
    };
    let w = send!(class(c"NSWindow"), c"alloc" => Id);
    let w = send!(w, c"initWithContentRect:styleMask:backing:defer:" => Id,
        CGRect = cg(f), usize = NS_WINDOW_STYLE, usize = NS_BACKING_STORE_BUFFERED, bool = false);
    send!(w, c"setReleasedWhenClosed:" => (), bool = false);
    send!(w, c"setCollectionBehavior:" => (), usize = FULL_SCREEN_NONE);
    let (cw, ch) = ((c[2] - c[0]).max(1) as u32, (c[3] - c[1]).max(1) as u32);
    let bounds_pt = CGRect {
        size: CGSize {
            width: f.width,
            height: f.height,
        },
        ..Default::default()
    };
    // The content view holds the view that shows the task and takes its
    // input (a layer-hosting view, which may have no subviews of its own)
    // and, above it, the back hint.
    let container = send!(class(c"NSView"), c"alloc" => Id);
    let container = send!(container, c"initWithFrame:" => Id, CGRect = bounds_pt);
    let view = crate::input::view(bounds_pt);
    send!(view, c"setAutoresizingMask:" => (), usize = SIZABLE);
    // One pixel per pixel from the top left: while the window and the task
    // differ (a live resize), the content is not stretched.
    let layer = crate::window::metal_layer(device, cw, ch, screen.scale, "topLeft");
    send!(view, c"setLayer:" => (), Id = layer);
    send!(view, c"setWantsLayer:" => (), bool = true);
    send!(container, c"addSubview:" => (), Id = view);
    // A launch not yet drawn shows its splash over the task.
    if with(|s| s.splash.is_some()) == Some(true) {
        let splash = splash_view(bounds_pt);
        send!(container, c"addSubview:" => (), Id = splash);
        with(|s| s.splash.as_mut().map(|sp| sp.views.push(splash)));
    }
    send!(w, c"setContentView:" => (), Id = container);
    release(container);
    send!(w, c"makeFirstResponder:" => bool, Id = view);
    back_hint(container);
    send!(w, c"setDelegate:" => (), Id = delegate());
    if !full {
        place(&screen, w, c);
    }
    let t = TaskWindow {
        window: w,
        layer,
        view,
        bounds: b,
        visible: true,
        closed: false,
        moved: None,
        user: None,
        full_screen: FullScreen::default(),
        app_hidden: false,
    };
    send!(w, c"setTitle:" => (), Id = nsstring(&info.title()));
    crate::titlebar::set(w, info.primary_color, info.background_color);
    with(|s| {
        s.tasks.insert(task, t);
    });
    let app = send!(class(c"NSApplication"), c"sharedApplication" => Id);
    send!(w, c"makeKeyAndOrderFront:" => (), Id = std::ptr::null_mut());
    send!(app, c"activateIgnoringOtherApps:" => (), bool = true);
    // The splash moved into the task's window.
    if let Some(Some(sw)) = with(|s| s.splash.as_mut().and_then(|sp| sp.window.take())) {
        send!(sw, c"close" => ());
        release(sw);
    }
    // The screen may not take the window where the task is (above the menu
    // bar, over the Dock): showing it moves it, and the task follows.
    let placed = window_content(&screen, w);
    with(|s| s.applying = false);
    // For `screencapture -l`, and for the server's stacking.
    let number = send!(w, c"windowNumber" => isize);
    eprintln!("aim-display: task {task} window {number}");
    window_order(task, number);
    if placed != c && !full {
        set_bounds(task, placed);
    }
    float(task);
    full_screen(task);
    update_targets(Some(task));
}

/// A window whose task is in picture-in-picture floats above the others,
/// on every space, and keeps its proportions when resized; one whose task
/// left it no longer does. A fullscreen or freeform task's can take the
/// full screen; another's (a task in a root task, or one whose bridge
/// does not say) zooms. A window in the full screen keeps all that until
/// it leaves.
pub(super) fn float(task: i32) {
    let Some(Some((w, c, info))) = with(|s| {
        let t = s.tasks.get(&task)?;
        if t.full_screen.places() {
            return None;
        }
        Some((t.window, t.bounds, s.infos.get(&task)?.clone()))
    }) else {
        return;
    };
    let pinned = info.pinned;
    let (level, behavior) = if pinned {
        (FLOATING_LEVEL, FULL_SCREEN_NONE | ALL_SPACES)
    } else if matches!(
        info.windowing_mode,
        windowing_mode::FULLSCREEN | windowing_mode::FREEFORM
    ) {
        (NORMAL_LEVEL, FULL_SCREEN_PRIMARY)
    } else {
        (NORMAL_LEVEL, FULL_SCREEN_NONE)
    };
    send!(w, c"setLevel:" => (), isize = level);
    send!(w, c"setCollectionBehavior:" => (), usize = behavior);
    // Either replaces the other.
    if pinned {
        send!(w, c"setContentAspectRatio:" => (), CGSize = CGSize {
            width: (c[2] - c[0]).max(1) as f64,
            height: (c[3] - c[1]).max(1) as f64,
        });
    } else {
        send!(w, c"setContentResizeIncrements:" => (), CGSize = CGSize {
            width: 1.0,
            height: 1.0,
        });
    }
}

/// The window goes into or out of the full screen as its task's windowing
/// mode says, unless it is on its way or the task has yet to answer the
/// user.
pub(super) fn full_screen(task: i32) {
    let Some(Some(w)) = with(|s| {
        let t = s.tasks.get(&task).filter(|t| !t.closed)?;
        let mode = s.infos.get(&task)?.windowing_mode;
        t.full_screen.toggle(mode).then_some(t.window)
    }) else {
        return;
    };
    send!(w, c"toggleFullScreen:" => (), Id = std::ptr::null_mut());
}

/// A window's frame centered where Android places a new freeform task.
pub(super) fn freeform_frame() -> Frame {
    let screen = send!(class(c"NSScreen"), c"mainScreen" => Id);
    let area = frame(send!(screen, c"visibleFrame" => CGRect));
    fit(area, SPLASH.width, SPLASH.height, area)
}
