//! Turning, moving, raising and closing a task's window.

use super::*;

/// An activity of `task` asked for orientation `o`: the window's content
/// turns to its proportions around its centre, within the screen's
/// visible part, or (for none) back to the size the user gave it. The
/// window's resize resizes the task, as the user's does.
pub(super) fn orient(task: i32, o: u32) {
    let Some(Some((w, user))) = with(|s| {
        let t = s
            .tasks
            .get(&task)
            .filter(|t| !t.closed && !t.full_screen.places())?;
        Some((t.window, t.user))
    }) else {
        return;
    };
    if send!(w, c"inLiveResize" => bool) {
        return;
    }
    let whole = send!(w, c"frame" => CGRect);
    let c = frame(send!(w, c"contentRectForFrameRect:" => CGRect, CGRect = whole));
    // Below the menu bar and beside the Dock, with room for the title bar.
    let screen = send!(class(c"NSScreen"), c"mainScreen" => Id);
    let mut area = frame(send!(screen, c"visibleFrame" => CGRect));
    area.height -= whole.size.height - c.height;
    let turned = match o {
        orientation::LANDSCAPE | orientation::PORTRAIT => {
            turn(c, o == orientation::LANDSCAPE, area).map(|f| {
                (
                    f,
                    Some(user.unwrap_or(CGSize {
                        width: c.width,
                        height: c.height,
                    })),
                )
            })
        }
        _ => user.map(|u| (fit(c, u.width, u.height, area), None)),
    };
    let Some((f, user)) = turned else {
        return;
    };
    with(|s| {
        if let Some(t) = s.tasks.get_mut(&task) {
            t.user = user;
        }
    });
    let f = send!(w, c"frameRectForContentRect:" => CGRect, CGRect = cg(f));
    send!(w, c"setFrame:display:" => (), CGRect = f, bool = true);
}

pub(super) fn set_bounds(task: i32, b: [i32; 4]) {
    request(window::SET_BOUNDS, task, b);
}

/// Completion of an explicit launch also restores its minimized task, or
/// one on its way out of the full screen to minimize. Ordinary
/// focus/stacking records keep the user's minimized windows so.
pub(super) fn restore(task: i32) {
    if let Some(Some(w)) = with(|s| {
        let t = s.tasks.get_mut(&task)?;
        t.full_screen.back();
        Some(t.window)
    }) {
        send!(w, c"deminiaturize:" => (), Id = std::ptr::null_mut());
        front(task, 0);
    }
}

/// Android brought `task` to the front.
pub(super) fn front(task: i32, relative: isize) {
    let Some(w) = with(|s| {
        s.front = Some(task);
        let t = s.tasks.get(&task).filter(|t| !t.closed)?;
        s.applying = true;
        Some(t.window)
    }) else {
        return;
    };
    release_held(None);
    if let Some(w) = w {
        let app = send!(class(c"NSApplication"), c"sharedApplication" => Id);
        let key = send!(w, c"isKeyWindow" => bool);
        let minimized = send!(w, c"isMiniaturized" => bool);
        if !minimized {
            if !send!(app, c"isActive" => bool) {
                // A zero anchor would raise above other Mac apps. Only
                // reorder against a known AIM window, at its current depth.
                let number = send!(w, c"windowNumber" => isize);
                if relative > 0
                    && relative != number
                    && send!(w, c"isVisible" => bool)
                    && !send!(app, c"isHidden" => bool)
                {
                    send!(w, c"orderWindow:relativeTo:" => (), isize = 1, isize = relative);
                    window_order(task, number);
                }
            } else if !key {
                send!(w, c"makeKeyAndOrderFront:" => (), Id = std::ptr::null_mut());
                window_order(task, send!(w, c"windowNumber" => isize));
            }
        }
        with(|s| s.applying = false);
    }
}

/// The task is gone: its window closes.
pub(super) fn remove(task: i32) {
    with(|s| {
        s.infos.remove(&task);
        if s.front == Some(task) {
            s.front = None;
        }
    });
    close_window(task);
}

/// Close the task's window here.
pub(super) fn close_window(task: i32) {
    window_order(task, 0);
    let Some(Some(t)) = with(|s| {
        let t = s.tasks.remove(&task);
        s.applying = true;
        t
    }) else {
        with(|s| s.applying = false);
        return;
    };
    if !t.closed {
        send!(t.window, c"close" => ());
    }
    with(|s| s.applying = false);
    update_targets(None);
    send!(t.window, c"setDelegate:" => (), Id = std::ptr::null_mut());
    release(t.layer);
    release(t.view);
    release(t.window);
}
