//! The splash and the back hint.

use super::create::freeform_frame;
use super::*;

/// The app's launch starts (in a window host): until it has drawn its
/// first frame, a window shows the splash at once, and then the task's
/// window over the task (docs/m1-shell.md, D4). Android draws no starting
/// window without WMShell.
pub fn splash() {
    if with(|s| s.tasks.is_empty() && s.splash.is_none()) != Some(true) {
        return;
    }
    let c = freeform_frame();
    let w = send!(class(c"NSWindow"), c"alloc" => Id);
    let w = send!(w, c"initWithContentRect:styleMask:backing:defer:" => Id,
        CGRect = cg(c), usize = NS_WINDOW_STYLE, usize = NS_BACKING_STORE_BUFFERED, bool = false);
    send!(w, c"setReleasedWhenClosed:" => (), bool = false);
    send!(w, c"setCollectionBehavior:" => (), usize = FULL_SCREEN_NONE);
    let title = crate::shim::info("CFBundleDisplayName").unwrap_or_default();
    send!(w, c"setTitle:" => (), Id = nsstring(&title));
    let view = splash_view(CGRect {
        size: CGSize {
            width: c.width,
            height: c.height,
        },
        ..Default::default()
    });
    send!(w, c"setContentView:" => (), Id = view);
    release(view);
    send!(w, c"makeKeyAndOrderFront:" => (), Id = std::ptr::null_mut());
    let app = send!(class(c"NSApplication"), c"sharedApplication" => Id);
    send!(app, c"activateIgnoringOtherApps:" => (), bool = true);
    // On screen now, not once the run loop turns: the host may not run it
    // yet.
    send!(class(c"CATransaction"), c"flush" => ());
    with(|s| {
        s.splash = Some(Splash {
            window: Some(w),
            views: Vec::new(),
        })
    });
}

/// The app's splash screen background in the Mac's appearance, as its
/// shim names it (`AIMSplashBackground`, `AIMSplashBackgroundDark`), else
/// the window background.
fn splash_background() -> Id {
    let app = send!(class(c"NSApplication"), c"sharedApplication" => Id);
    let appearance = send!(app, c"effectiveAppearance" => Id);
    let names = [
        nsstring("NSAppearanceNameAqua"),
        nsstring("NSAppearanceNameDarkAqua"),
    ];
    let names = send!(class(c"NSArray"), c"arrayWithObjects:count:" => Id,
        *const Id = names.as_ptr(), usize = names.len());
    let best = send!(appearance, c"bestMatchFromAppearancesWithNames:" => Id, Id = names);
    let key = if !best.is_null() && text(best) == "NSAppearanceNameDarkAqua" {
        "AIMSplashBackgroundDark"
    } else {
        "AIMSplashBackground"
    };
    let argb =
        crate::shim::info(key).and_then(|v| u32::from_str_radix(v.strip_prefix('#')?, 16).ok());
    let Some(argb) = argb else {
        return send!(class(c"NSColor"), c"windowBackgroundColor" => Id);
    };
    let [a, r, g, b] = argb.to_be_bytes().map(|c| f64::from(c) / 255.0);
    send!(class(c"NSColor"), c"colorWithSRGBRed:green:blue:alpha:" => Id,
        f64 = r, f64 = g, f64 = b, f64 = a)
}

/// The app's icon, centered on its splash background, filling `frame`.
pub(super) fn splash_view(frame: CGRect) -> Id {
    let v = send!(class(c"NSView"), c"alloc" => Id);
    let v = send!(v, c"initWithFrame:" => Id, CGRect = frame);
    send!(v, c"setAutoresizingMask:" => (), usize = SIZABLE);
    send!(v, c"setWantsLayer:" => (), bool = true);
    let background = send!(splash_background(), c"CGColor" => Id);
    let layer = send!(v, c"layer" => Id);
    send!(layer, c"setBackgroundColor:" => (), Id = background);
    let app = send!(class(c"NSApplication"), c"sharedApplication" => Id);
    let image = send!(app, c"applicationIconImage" => Id);
    let icon = send!(class(c"NSImageView"), c"imageViewWithImage:" => Id, Id = image);
    send!(icon, c"setFrame:" => (), CGRect = CGRect {
        x: (frame.size.width - SPLASH_ICON) / 2.0,
        y: (frame.size.height - SPLASH_ICON) / 2.0,
        size: CGSize {
            width: SPLASH_ICON,
            height: SPLASH_ICON,
        },
    });
    send!(icon, c"setAutoresizingMask:" => (), usize = CENTERED);
    send!(v, c"addSubview:" => (), Id = icon);
    v
}

/// The launch has drawn its first frame, or ended without one: the
/// splash goes.
pub(super) fn drawn() {
    let Some(Some(splash)) = with(|s| s.splash.take()) else {
        return;
    };
    for v in splash.views {
        send!(v, c"removeFromSuperview" => ());
        release(v);
    }
    if let Some(w) = splash.window {
        send!(w, c"close" => ());
        release(w);
    }
}

/// The defaults the back hint's dismissal is kept in.
fn defaults() -> Id {
    let d = send!(class(c"NSUserDefaults"), c"alloc" => Id);
    send!(d, c"initWithSuiteName:" => Id, Id = nsstring(DEFAULTS))
}

/// Tell how to go back, at the bottom of the window's `content`, once:
/// until the hint is dismissed, in the first window of each run.
pub(super) fn back_hint(content: Id) {
    static SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let d = defaults();
    let dismissed = send!(d, c"boolForKey:" => bool, Id = nsstring(HINT_DISMISSED));
    release(d);
    if dismissed || SHOWN.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let button = send!(class(c"NSButton"),
        c"buttonWithTitle:target:action:" => Id,
        Id = nsstring(&format!("{HINT}   \u{2715}")), Id = hint_target(), Sel = sel(c"dismiss:"));
    send!(button, c"setBordered:" => (), bool = false);
    send!(button, c"sizeToFit" => ());
    let size = send!(button, c"frame" => CGRect).size;
    // A dark, rounded HUD behind it, legible over any content.
    let pad = 8.0;
    let plate = CGSize {
        width: size.width + 2.0 * pad,
        height: size.height + 2.0 * pad,
    };
    let area = send!(content, c"bounds" => CGRect).size;
    let hud = send!(class(c"NSVisualEffectView"), c"alloc" => Id);
    let hud = send!(hud, c"initWithFrame:" => Id, CGRect = CGRect {
        x: ((area.width - plate.width) / 2.0).max(0.0),
        y: 16.0,
        size: plate,
    });
    send!(hud, c"setMaterial:" => (), isize = HUD_MATERIAL);
    send!(hud, c"setBlendingMode:" => (), isize = WITHIN_WINDOW);
    send!(hud, c"setState:" => (), isize = ACTIVE);
    let dark = send!(class(c"NSAppearance"), c"appearanceNamed:" => Id,
        Id = nsstring("NSAppearanceNameVibrantDark"));
    send!(hud, c"setAppearance:" => (), Id = dark);
    send!(hud, c"setWantsLayer:" => (), bool = true);
    let layer = send!(hud, c"layer" => Id);
    send!(layer, c"setCornerRadius:" => (), f64 = plate.height / 2.0);
    send!(layer, c"setMasksToBounds:" => (), bool = true);
    send!(button, c"setFrameOrigin:" => (), CGPoint = CGPoint { x: pad, y: pad });
    send!(hud, c"addSubview:" => (), Id = button);
    send!(hud, c"setAutoresizingMask:" => (), usize = BOTTOM_CENTER);
    send!(content, c"addSubview:" => (), Id = hud);
    release(hud);
}

pub(super) extern "C" fn dismiss_hint(_: Id, _: Sel, button: Id) {
    let hud = send!(button, c"superview" => Id);
    send!(hud, c"removeFromSuperview" => ());
    let d = defaults();
    send!(d, c"setBool:forKey:" => (), bool = true, Id = nsstring(HINT_DISMISSED));
    release(d);
}
