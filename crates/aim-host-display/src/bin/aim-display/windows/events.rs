//! What AppKit reports of a window.

use super::create::follow;
use super::placement::set_bounds;
use super::*;

/// The window moved or was resized: the task follows.
pub(super) fn moved(note: Id) {
    let Some((task, w)) = task_of(note) else {
        return;
    };
    let Some(Some(b)) = with(|s| {
        let t = s.tasks.get_mut(&task)?;
        // AppKit's frames in and out of the full screen are not the user's.
        if t.full_screen.places() {
            return None;
        }
        t.moved = Some(Instant::now());
        let b = window_content(&s.screen, w);
        (b != t.bounds).then_some(b)
    }) else {
        return;
    };
    set_bounds(task, b);
}

pub(super) extern "C" fn did_move(_: Id, _: Sel, note: Id) {
    moved(note);
}

pub(super) extern "C" fn did_resize(_: Id, _: Sel, note: Id) {
    let w = send!(note, c"object" => Id);
    // A live resize resizes the task once, at its end.
    if !send!(w, c"inLiveResize" => bool) {
        moved(note);
    }
}

pub(super) extern "C" fn did_end_live_resize(_: Id, _: Sel, note: Id) {
    // The user's own size, which a request for no orientation keeps.
    if let Some((task, _)) = task_of(note) {
        with(|s| s.tasks.get_mut(&task).map(|t| t.user = None));
    }
    moved(note);
}

pub(super) extern "C" fn did_become_key(_: Id, _: Sel, note: Id) {
    if let Some((task, _)) = task_of(note) {
        focus(task);
    }
}

/// Make `task` the focused one, unless it is (in the server, which alone
/// knows which task is in front; a window host asks it).
pub fn focus(task: i32) {
    if let Some(Some(w)) = with(|s| s.tasks.get(&task).map(|t| t.window)) {
        window_order(task, send!(w, c"windowNumber" => isize));
    }
    if crate::shim::is_host() || with(|s| s.front != Some(task)) == Some(true) {
        request(window::FOCUS, task, [0; 4]);
    }
}

pub(super) extern "C" fn should_close(_: Id, _: Sel, w: Id) -> bool {
    let task = with(|s| {
        s.tasks
            .iter_mut()
            .find(|(_, t)| t.window == w)
            .map(|(&task, t)| {
                t.closed = true;
                task
            })
    })
    .flatten();
    if let Some(task) = task {
        window_order(task, 0);
        request(window::CLOSE, task, [0; 4]);
        update_targets(None);
    }
    true
}

/// A PiP window's zoom button expands its task; ordinary windows keep AppKit's zoom.
pub(super) extern "C" fn should_zoom(_: Id, _: Sel, w: Id, _: CGRect) -> bool {
    let task = with(|s| pip_to_expand(s, w)).flatten();
    if let Some(task) = task {
        request(window::EXPAND_PIP, task, [0; 4]);
    }
    task.is_none()
}

pub(super) fn pip_to_expand(s: &State, w: Id) -> Option<i32> {
    if s.applying {
        return None;
    }
    s.tasks.iter().find_map(|(&task, t)| {
        (t.window == w && !t.closed && s.infos.get(&task).is_some_and(|i| i.pinned)).then_some(task)
    })
}

/// Activation raises this application's windows together. Read only
/// this process's AppKit windows and report their relative order.
pub extern "C" fn did_activate(_: Id, _: Sel, _: Id) {
    let app = send!(class(c"NSApplication"), c"sharedApplication" => Id);
    let windows = send!(app, c"orderedWindows" => Id);
    for i in (0..send!(windows, c"count" => usize)).rev() {
        let w = send!(windows, c"objectAtIndex:" => Id, usize = i);
        let task = with(|s| {
            s.tasks
                .iter()
                .find(|(_, t)| t.window == w && !t.closed)
                .map(|(&t, _)| t)
        })
        .flatten();
        if let Some(task) = task
            && send!(w, c"isVisible" => bool)
            && !send!(w, c"isMiniaturized" => bool)
        {
            window_order(task, send!(w, c"windowNumber" => isize));
        }
    }
}

pub extern "C" fn did_hide(_: Id, _: Sel, _: Id) {
    for (task, _) in window_numbers() {
        window_order(task, 0);
    }
}

/// A window back from the Dock is in the full screen again for a
/// fullscreen task; one its app's going home minimized brings back the
/// app's others.
pub(super) extern "C" fn did_deminiaturize(_: Id, _: Sel, note: Id) {
    if let Some((task, w)) = task_of(note) {
        window_order(task, send!(w, c"windowNumber" => isize));
        let others = with(|s| {
            let t = s.tasks.get_mut(&task)?;
            t.full_screen.back();
            if !std::mem::take(&mut t.app_hidden) {
                return None;
            }
            let windows = app_windows(s, task);
            Some(
                s.tasks
                    .values_mut()
                    .filter(|t| t.app_hidden && windows.contains(&t.window))
                    .map(|t| {
                        t.app_hidden = false;
                        t.window
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .flatten()
        .unwrap_or_default();
        full_screen(task);
        for w in others {
            send!(w, c"deminiaturize:" => (), Id = std::ptr::null_mut());
        }
    }
}

/// A minimized window's task goes behind the visible ones.
pub(super) extern "C" fn did_miniaturize(_: Id, _: Sel, note: Id) {
    if let Some((task, _)) = task_of(note) {
        window_order(task, 0);
    }
    if crate::shim::is_host() {
        crate::shim::restack();
    } else {
        restack();
    }
}

/// Stack the tasks as the screen stacks their windows (in the server):
/// focus the visible ones from the back to the front. The windows of all
/// cooperating hosts count, using their reported ordering.
pub fn restack() {
    let tasks = with(|s| s.order.iter().map(|&(t, _)| t).collect::<Vec<_>>()).unwrap_or_default();
    for task in tasks {
        request(window::FOCUS, task, [0; 4]);
    }
}

/// AppKit moves window `w` into (`on`) or out of the full screen: what the
/// user did asks the task for fullscreen or freeform.
fn will_full_screen(w: Id, on: bool) {
    let asked = with(|s| {
        let (&task, t) = s.tasks.iter_mut().find(|(_, t)| t.window == w)?;
        let mode = s.infos.get(&task).map_or(0, |i| i.windowing_mode);
        Some((task, t.full_screen.will(on, mode)?))
    })
    .flatten();
    if let Some((task, mode)) = asked {
        send(Record {
            op: window::SET_WINDOWING_MODE,
            task,
            windowing_mode: mode,
            ..Default::default()
        });
    }
}

/// Window `w` is in the full screen (`on`) or not, as it went or as AppKit
/// left it: it follows its task's windowing mode again, and minimizes if
/// its task went away meanwhile.
fn did_full_screen(w: Id, on: bool) {
    let Some(Some((task, minimizes))) = with(|s| {
        let (&task, t) = s.tasks.iter_mut().find(|(_, t)| t.window == w)?;
        t.full_screen.did(on);
        Some((task, t.full_screen.minimizes()))
    }) else {
        return;
    };
    if !on {
        follow(task);
        float(task);
    }
    if minimizes {
        send!(w, c"miniaturize:" => (), Id = std::ptr::null_mut());
    } else {
        full_screen(task);
    }
}

pub(super) extern "C" fn will_enter_full_screen(_: Id, _: Sel, note: Id) {
    will_full_screen(send!(note, c"object" => Id), true);
}

pub(super) extern "C" fn did_enter_full_screen(_: Id, _: Sel, note: Id) {
    did_full_screen(send!(note, c"object" => Id), true);
}

pub(super) extern "C" fn will_exit_full_screen(_: Id, _: Sel, note: Id) {
    will_full_screen(send!(note, c"object" => Id), false);
}

pub(super) extern "C" fn did_exit_full_screen(_: Id, _: Sel, note: Id) {
    did_full_screen(send!(note, c"object" => Id), false);
}

pub(super) extern "C" fn did_fail_to_enter_full_screen(_: Id, _: Sel, w: Id) {
    did_full_screen(w, false);
}

pub(super) extern "C" fn did_fail_to_exit_full_screen(_: Id, _: Sel, w: Id) {
    did_full_screen(w, true);
}

pub(super) extern "C" fn did_change_occlusion(_: Id, _: Sel, note: Id) {
    let w = send!(note, c"object" => Id);
    let visible = send!(w, c"occlusionState" => usize) & OCCLUSION_VISIBLE != 0;
    let changed = with(|s| {
        let (&task, t) = s.tasks.iter_mut().find(|(_, t)| t.window == w)?;
        (t.visible != visible).then(|| {
            t.visible = visible;
            task
        })
    })
    .flatten();
    if let Some(task) = changed {
        update_targets(visible.then_some(task));
    }
}
