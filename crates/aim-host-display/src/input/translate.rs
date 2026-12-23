//! Window events to device events: what `aim-display`'s views report,
//! already reduced to plain values, becomes evdev packets. Tests drive this
//! the same way the views do.
//!
//! - **Pointer.** The primary button is one finger on the touchscreen
//!   (multitouch protocol B). A point in the view (points, origin at the
//!   bottom left) maps to the display's pixels through the layer's aspect
//!   fit (`resizeAspect`), so the mapping holds at any window size and
//!   backing scale. A press outside the picture is ignored; a drag that
//!   leaves it is clamped to the edge. Everything else the pointer does is
//!   the mouse's, an absolute pointer at the same pixel: hovering (the
//!   tool in range), the right, middle, back and forward buttons, and
//!   scrolling.
//! - **Scrolling.** Both axes, where the pointer is: `REL_WHEEL_HI_RES` and
//!   `REL_HWHEEL_HI_RES` (120 per unit) and whole units, in the direction
//!   the Mac's own content would move. A unit is what Android scrolls for
//!   one (`AXIS_VSCROLL` 1.0: 64 dp), so a trackpad's deltas, in pixels,
//!   move the content as far as the fingers; a wheel's lines are units.
//! - **Pinch and rotate.** A trackpad's magnify and rotate gestures are two
//!   fingers on the touchscreen centered on the pointer, which spread and
//!   turn with the gesture, as on a phone.
//! - **Smart zoom.** A trackpad's two-finger double tap is a double tap
//!   where the pointer is ([`double_tap`]).
//! - **Keys.** Physical keys ([`keymap`](super::keymap)) through the
//!   keyboard's keymap, down and up. Key repeat is Android's (the keyboard
//!   declares no `EV_REP`), so AppKit's repeats are dropped.
//! - **Command.** The Mac's shortcut key is Android's Ctrl: Cmd+C, V, X,
//!   A, Z and every other Cmd+key press and release Ctrl and the key.
//!   Cmd+Left and Right are Home and End, Cmd+Up and Down Ctrl+Home and
//!   Ctrl+End, as in a Mac text field. Cmd+Delete deletes to the line's
//!   start (Shift+Home, then Backspace), Cmd+Forward Delete to its end.
//!   Command itself does not reach Android (whose Meta taps and
//!   Meta+letter shortcuts it would trigger).
//! - **Option** is Alt, except that Option+Left and Right move by word
//!   and Option+Delete and Forward Delete delete one: Android's Ctrl with
//!   the key (its Alt there moves to the line's edge and deletes the whole
//!   line). Shift, held, extends the selection, as on the Mac.
//! - **Back.** The Mac's ways back are the keyboard's `KEY_BACK`
//!   (`Generic.kl`: BACK): Cmd+[, the mouse's back button and a two-finger
//!   swipe to the right. A trackpad gesture that starts mostly rightward
//!   is a swipe, not horizontal scrolling. Esc stays Esc (`KEY_ESC`), for
//!   the apps and games that use it; Android 16 turns an Esc no app
//!   handles into closing system dialogs, not Back (its `Generic.kcm`
//!   fallback to BACK is intercepted first).
//! - **The screens.** The Mac's main display sleeping or its session
//!   locking presses the keyboard's `KEY_SLEEP`, the screens showing
//!   windows again `KEY_WAKEUP` (`Generic.kl`: SLEEP, WAKEUP), which
//!   PhoneWindowManager turns into `goToSleep(SLEEP_BUTTON)` and a wake.
//!   A reader that opens the keyboard while they show nothing gets
//!   `KEY_SLEEP` pressed, for the press it was not there for.

use std::sync::Mutex;

use super::codes::*;
use super::cursor::Hotspots;
use super::keymap::{self, Modifier};
use super::server::Devices;
use super::{KEYBOARD, MOUSE, TOUCHSCREEN};

/// What Android scrolls for one scroll unit, in dp
/// (`config_verticalScrollFactor`).
pub const SCROLL_UNIT_DP: f64 = 64.0;
/// A horizontal two-finger swipe this far (points) is Back.
pub const SWIPE_BACK_POINTS: f64 = 80.0;
/// How far (points) a trackpad gesture moves before it is a swipe or
/// scrolling.
pub const SWIPE_DECIDE_POINTS: f64 = 8.0;
/// The two fingers of a pinch start this far apart (mm): above Android's
/// smallest scaling span (27 mm), so the first change already zooms.
pub const PINCH_SPAN_MM: f64 = 40.0;
/// The macOS virtual key of `[`.
const MAC_LEFT_BRACKET: u16 = 0x21;
// The macOS virtual keys of the arrows.
const MAC_LEFT: u16 = 0x7b;
const MAC_RIGHT: u16 = 0x7c;
const MAC_DOWN: u16 = 0x7d;
const MAC_UP: u16 = 0x7e;
// The macOS virtual keys of Delete and Forward Delete.
const MAC_DELETE: u16 = 0x33;
const MAC_FORWARD_DELETE: u16 = 0x75;
/// `NSEventModifierFlagOption`.
pub const OPTION: u64 = 1 << 19;
/// `NSEventModifierFlagCommand`.
pub const COMMAND: u64 = 1 << 20;
/// The display pixel under view point `(x, y)` (origin at the bottom left)
/// of a `view_w` x `view_h` point view showing a `width` x `height` pixel
/// display aspect-fitted and centered; None outside the picture.
pub fn to_display(
    x: f64,
    y: f64,
    view_w: f64,
    view_h: f64,
    width: u32,
    height: u32,
) -> Option<(i32, i32)> {
    let (px, py) = to_display_unclamped(x, y, view_w, view_h, width, height)?;
    let inside = (0.0..width as f64).contains(&px) && (0.0..height as f64).contains(&py);
    inside.then_some((px as i32, py as i32))
}

/// As [`to_display`], clamped to the picture's edge.
pub fn to_display_clamped(
    x: f64,
    y: f64,
    view_w: f64,
    view_h: f64,
    width: u32,
    height: u32,
) -> Option<(i32, i32)> {
    let (px, py) = to_display_unclamped(x, y, view_w, view_h, width, height)?;
    let c = |v: f64, n: u32| v.clamp(0.0, n as f64 - 1.0) as i32;
    Some((c(px, width), c(py, height)))
}

fn to_display_unclamped(
    x: f64,
    y: f64,
    view_w: f64,
    view_h: f64,
    width: u32,
    height: u32,
) -> Option<(f64, f64)> {
    if view_w <= 0.0 || view_h <= 0.0 || width == 0 || height == 0 {
        return None;
    }
    // Points per display pixel, and the picture's offset in the view.
    let scale = (view_w / width as f64).min(view_h / height as f64);
    let ox = (view_w - width as f64 * scale) / 2.0;
    let oy = (view_h - height as f64 * scale) / 2.0;
    let px = (x - ox) / scale;
    let from_bottom = (y - oy) / scale;
    Some((px, height as f64 - from_bottom))
}

/// A double tap ending at `t` (ns): the primary button's phases and
/// times. Android's GestureDetector takes taps shorter than `TAP_TIMEOUT`
/// (100 ms), the second down 40 to 300 ms after the first up
/// (`DOUBLE_TAP_MIN_TIME`, `DOUBLE_TAP_TIMEOUT`), as a double tap. The
/// taps lie before `t`, as the gesture did: EventHub takes a time in the
/// future as the present.
pub fn double_tap(t: i64) -> [(Phase, i64); 4] {
    const MS: i64 = 1_000_000;
    [
        (Phase::Down, t - 150 * MS),
        (Phase::Up, t - 110 * MS),
        (Phase::Down, t - 40 * MS),
        (Phase::Up, t),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Down,
    Drag,
    Up,
}

/// A trackpad gesture's phase (`NSEvent.phase`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gesture {
    Began,
    Changed,
    Ended,
}

/// The mouse's buttons other than the primary one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Right,
    Middle,
    Back,
    Forward,
}

impl Button {
    fn code(self) -> u16 {
        match self {
            Button::Right => BTN_RIGHT,
            Button::Middle => BTN_MIDDLE,
            Button::Back => BTN_SIDE,
            Button::Forward => BTN_EXTRA,
        }
    }
}

/// A trackpad's two-finger gesture other than scrolling.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Twist {
    /// `magnification`: the span grows by this fraction.
    Magnify(f64),
    /// `rotation`: degrees, counterclockwise.
    Rotate(f64),
}

/// One `scrollWheel:`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Scroll {
    /// The pointer, in display pixels.
    pub x: f64,
    pub y: f64,
    /// How far the content moves, right and down positive: display pixels
    /// when `precise` (a trackpad), else lines (a wheel).
    pub dx: f64,
    pub dy: f64,
    pub precise: bool,
    /// After the fingers lifted (`momentumPhase`).
    pub momentum: bool,
    /// A trackpad gesture that may swipe back ("swipe between pages" on):
    /// its phase and the fingers' motion (points, right and down positive).
    pub swipe: Option<(Gesture, f64, f64)>,
}

/// What a trackpad gesture turned out to be.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Axis {
    #[default]
    Undecided,
    Scroll,
    Back,
}

#[derive(Default)]
struct Swipe {
    /// The fingers' travel in this gesture.
    x: f64,
    y: f64,
    axis: Axis,
    /// Back was pressed.
    done: bool,
    /// Horizontal scrolling held back while undecided.
    held: f64,
    /// The last gesture was a swipe: its momentum does not scroll.
    quiet: bool,
}

struct Pinch {
    center: (f64, f64),
    area: [f64; 4],
    span: f64,
    /// Radians, counterclockwise.
    angle: f64,
    magnify: bool,
    rotate: bool,
}

#[derive(Default)]
struct Pointer {
    touching: bool,
    next_tracking_id: i32,
    /// Physical keys down: scan code and the key sent for it.
    keys: Vec<(u32, u16)>,
    /// The last Caps Lock state reported by AppKit; focus loss does not unlock it.
    caps_lock: bool,
    /// Scroll not sent yet, per axis (vertical, horizontal): fractions of a
    /// `_HI_RES` unit, and `_HI_RES` units not yet a whole unit.
    hi_res_rest: [f64; 2],
    unit_rest: [i32; 2],
    swipe: Swipe,
    pinch: Option<Pinch>,
    /// Mouse buttons down.
    buttons: Vec<Button>,
    hotspots: Hotspots,
}

/// The input side of the display server: its devices and the translation
/// state.
pub struct Input {
    devices: Devices,
    width: u32,
    height: u32,
    /// Display pixels per millimeter.
    px_per_mm: f64,
    /// Display pixels of one scroll unit at the device's density.
    scroll_unit_px: f64,
    state: Mutex<Pointer>,
}

impl Input {
    /// `width` x `height`: the display, in pixels, at `dpi`, showing the
    /// device at `density` (`ro.sf.lcd_density`).
    pub fn new(devices: Devices, width: u32, height: u32, dpi: f64, density: u32) -> Input {
        Input {
            devices,
            width,
            height,
            px_per_mm: dpi / 25.4,
            scroll_unit_px: crate::density::pixels(SCROLL_UNIT_DP, density),
            state: Mutex::new(Pointer::default()),
        }
    }

    /// The display pixel under view point `(x, y)` of a `view_w` x `view_h`
    /// view showing the whole display (device mode), unclamped.
    pub fn at(&self, x: f64, y: f64, view_w: f64, view_h: f64) -> Option<(f64, f64)> {
        to_display_unclamped(x, y, view_w, view_h, self.width, self.height)
    }

    /// Display pixels per point of a `view_w` x `view_h` view showing the
    /// whole display.
    pub fn pixels_per_point(&self, view_w: f64, view_h: f64) -> f64 {
        (self.width as f64 / view_w).max(self.height as f64 / view_h)
    }

    /// The whole display as an area.
    pub fn display(&self) -> [i32; 4] {
        [0, 0, self.width as i32, self.height as i32]
    }

    /// The primary button at view point `(x, y)` of a `view_w` x `view_h`
    /// view showing the whole display, at `t` (guest `CLOCK_MONOTONIC` ns).
    pub fn pointer(&self, phase: Phase, x: f64, y: f64, view_w: f64, view_h: f64, t: i64) {
        if let Some((px, py)) = self.at(x, y, view_w, view_h) {
            self.touch(phase, px, py, self.display(), t);
        }
    }

    /// The primary button at display pixel `(x, y)`, which `area` (left,
    /// top, right, bottom) bounds: a press outside it is ignored, a drag
    /// leaving it is clamped to its edge.
    pub fn touch(&self, phase: Phase, x: f64, y: f64, area: [i32; 4], t: i64) {
        let mut s = self.state.lock().unwrap();
        let [l, top, r, b] = area.map(|v| v as f64);
        match phase {
            Phase::Down => {
                let outside = !(l..r).contains(&x) || !(top..b).contains(&y);
                if s.touching || s.pinch.is_some() || outside {
                    return;
                }
                s.touching = true;
                let id = next_id(&mut s);
                self.devices.emit(
                    TOUCHSCREEN,
                    t,
                    &[
                        (EV_ABS, ABS_MT_SLOT, 0),
                        (EV_ABS, ABS_MT_TRACKING_ID, id),
                        (EV_ABS, ABS_MT_POSITION_X, x as i32),
                        (EV_ABS, ABS_MT_POSITION_Y, y as i32),
                        (EV_KEY, BTN_TOUCH, 1),
                    ],
                );
            }
            Phase::Drag if s.touching && l < r && top < b => {
                self.devices.emit(
                    TOUCHSCREEN,
                    t,
                    &[
                        (EV_ABS, ABS_MT_POSITION_X, x.clamp(l, r - 1.0) as i32),
                        (EV_ABS, ABS_MT_POSITION_Y, y.clamp(top, b - 1.0) as i32),
                    ],
                );
            }
            Phase::Up if s.touching => {
                s.touching = false;
                self.lift(t);
            }
            Phase::Drag | Phase::Up => {}
        }
    }

    fn lift(&self, t: i64) {
        self.devices.emit(
            TOUCHSCREEN,
            t,
            &[
                (EV_ABS, ABS_MT_SLOT, 0),
                (EV_ABS, ABS_MT_TRACKING_ID, -1),
                (EV_KEY, BTN_TOUCH, 0),
            ],
        );
    }

    /// The mouse's position, display pixel `(x, y)`, clamped to the display.
    fn place(&self, s: &mut Pointer, x: f64, y: f64) -> [(u16, u16, i32); 3] {
        let c = |v: f64, n: u32| v.clamp(0.0, n as f64 - 1.0) as i32;
        let (x, y) = (c(x, self.width), c(y, self.height));
        s.hotspots.pointer(x, y);
        [
            (EV_KEY, BTN_TOOL_MOUSE, 1),
            (EV_ABS, ABS_X, x),
            (EV_ABS, ABS_Y, y),
        ]
    }

    /// The pointer moved to display pixel `(x, y)` with no button down:
    /// the mouse hovers there.
    pub fn hover(&self, x: f64, y: f64, t: i64) {
        let at = self.place(&mut self.state.lock().unwrap(), x, y);
        self.devices.emit(MOUSE, t, &at);
    }

    /// The pointer's sprite, image `key` of `w` x `h` pixels, lies at
    /// display pixel `(x, y)`: its hot spot ([`Hotspots`]).
    pub fn hotspot(&self, key: u64, w: i32, h: i32, x: i32, y: i32) -> (i32, i32) {
        let mut s = self.state.lock().unwrap();
        s.hotspots.place(key, w, h, x, y)
    }

    /// The pointer left the display's windows: the mouse leaves (its tool
    /// out of range), unless a button is held.
    pub fn leave(&self, t: i64) {
        if self.state.lock().unwrap().buttons.is_empty() {
            self.devices.emit(MOUSE, t, &[(EV_KEY, BTN_TOOL_MOUSE, 0)]);
        }
    }

    /// Mouse button `b` down or up at display pixel `(x, y)`.
    pub fn button(&self, b: Button, down: bool, x: f64, y: f64, t: i64) {
        let mut s = self.state.lock().unwrap();
        s.buttons.retain(|&h| h != b);
        if down {
            s.buttons.push(b);
        }
        let [a, bx, by] = self.place(&mut s, x, y);
        self.devices
            .emit(MOUSE, t, &[a, bx, by, (EV_KEY, b.code(), down as i32)]);
    }

    /// `scrollWheel:`: the mouse scrolls where the pointer is; a trackpad
    /// gesture may instead be a swipe back.
    pub fn scroll(&self, e: Scroll, t: i64) {
        let mut s = self.state.lock().unwrap();
        let (mut dx, dy) = (e.dx, e.dy);
        match e.swipe {
            Some((Gesture::Began, fx, fy)) => {
                s.swipe = Swipe {
                    x: fx,
                    y: fy,
                    ..Default::default()
                };
            }
            Some((Gesture::Changed, fx, fy)) => {
                let w = &mut s.swipe;
                w.x += fx;
                w.y += fy;
                if w.axis == Axis::Undecided && w.x.hypot(w.y) >= SWIPE_DECIDE_POINTS {
                    w.axis = if w.x > 0.0 && w.x > 2.0 * w.y.abs() {
                        Axis::Back
                    } else {
                        Axis::Scroll
                    };
                    if w.axis == Axis::Scroll {
                        dx += std::mem::take(&mut w.held);
                    }
                }
                let back = w.axis == Axis::Back && !w.done && w.x >= SWIPE_BACK_POINTS;
                if back {
                    w.done = true;
                    drop(s);
                    self.tap(KEYBOARD_BACK, t);
                    return;
                }
            }
            Some((Gesture::Ended, ..)) => {
                s.swipe = Swipe {
                    quiet: s.swipe.axis == Axis::Back,
                    ..Default::default()
                };
                return;
            }
            None => {}
        }
        if e.momentum && s.swipe.quiet {
            return;
        }
        if e.swipe.is_some() {
            match s.swipe.axis {
                Axis::Back => return,
                Axis::Undecided => s.swipe.held += std::mem::take(&mut dx),
                Axis::Scroll => {}
            }
        }
        let unit = self.scroll_unit_px;
        let per_unit = |d: f64| if e.precise { d / unit } else { d };
        // Down is a positive REL_WHEEL (content moving down), right a
        // negative REL_HWHEEL (content moving right: scrolling left).
        let (v_units, v_whole) = units(&mut s, 0, per_unit(dy));
        let (h_units, h_whole) = units(&mut s, 1, -per_unit(dx));
        if v_units == 0 && h_units == 0 {
            return;
        }
        let [a, bx, by] = self.place(&mut s, e.x, e.y);
        self.devices.emit(
            MOUSE,
            t,
            &[
                a,
                bx,
                by,
                (EV_REL, REL_WHEEL, v_whole),
                (EV_REL, REL_HWHEEL, h_whole),
                (EV_REL, REL_WHEEL_HI_RES, v_units),
                (EV_REL, REL_HWHEEL_HI_RES, h_units),
            ],
        );
    }

    /// A pinch or rotation at display pixel `(x, y)` of `area`: two
    /// fingers centered there, spreading and turning with the gesture.
    pub fn twist(&self, twist: Twist, phase: Gesture, x: f64, y: f64, area: [i32; 4], t: i64) {
        let mut s = self.state.lock().unwrap();
        match phase {
            Gesture::Began => {
                if s.touching {
                    return;
                }
                if s.pinch.is_none() {
                    s.pinch = Some(Pinch {
                        center: (x, y),
                        area: area.map(|v| v as f64),
                        span: PINCH_SPAN_MM * self.px_per_mm,
                        angle: 0.0,
                        magnify: false,
                        rotate: false,
                    });
                    let ids = [next_id(&mut s), next_id(&mut s)];
                    let [a, b] = fingers(s.pinch.as_ref().unwrap());
                    self.devices.emit(
                        TOUCHSCREEN,
                        t,
                        &[
                            (EV_ABS, ABS_MT_SLOT, 0),
                            (EV_ABS, ABS_MT_TRACKING_ID, ids[0]),
                            (EV_ABS, ABS_MT_POSITION_X, a.0),
                            (EV_ABS, ABS_MT_POSITION_Y, a.1),
                            (EV_ABS, ABS_MT_SLOT, 1),
                            (EV_ABS, ABS_MT_TRACKING_ID, ids[1]),
                            (EV_ABS, ABS_MT_POSITION_X, b.0),
                            (EV_ABS, ABS_MT_POSITION_Y, b.1),
                            (EV_KEY, BTN_TOUCH, 1),
                        ],
                    );
                }
                let p = s.pinch.as_mut().unwrap();
                match twist {
                    Twist::Magnify(_) => p.magnify = true,
                    Twist::Rotate(_) => p.rotate = true,
                }
            }
            Gesture::Changed => {
                let Some(p) = &mut s.pinch else { return };
                match twist {
                    // Never closer than a finger's width.
                    Twist::Magnify(m) => p.span = (p.span * (1.0 + m)).max(8.0 * self.px_per_mm),
                    Twist::Rotate(deg) => p.angle += deg.to_radians(),
                }
                let [a, b] = fingers(p);
                self.devices.emit(
                    TOUCHSCREEN,
                    t,
                    &[
                        (EV_ABS, ABS_MT_SLOT, 0),
                        (EV_ABS, ABS_MT_POSITION_X, a.0),
                        (EV_ABS, ABS_MT_POSITION_Y, a.1),
                        (EV_ABS, ABS_MT_SLOT, 1),
                        (EV_ABS, ABS_MT_POSITION_X, b.0),
                        (EV_ABS, ABS_MT_POSITION_Y, b.1),
                    ],
                );
            }
            Gesture::Ended => {
                let Some(p) = &mut s.pinch else { return };
                match twist {
                    Twist::Magnify(_) => p.magnify = false,
                    Twist::Rotate(_) => p.rotate = false,
                }
                if !p.magnify && !p.rotate {
                    s.pinch = None;
                    self.lift_two(t);
                }
            }
        }
    }

    fn lift_two(&self, t: i64) {
        self.devices.emit(
            TOUCHSCREEN,
            t,
            &[
                (EV_ABS, ABS_MT_SLOT, 0),
                (EV_ABS, ABS_MT_TRACKING_ID, -1),
                (EV_ABS, ABS_MT_SLOT, 1),
                (EV_ABS, ABS_MT_TRACKING_ID, -1),
                (EV_KEY, BTN_TOUCH, 0),
            ],
        );
    }

    /// Press and release `key` (a Linux key, or [`KEYBOARD_BACK`]).
    fn tap(&self, key: u16, t: i64) {
        let code = if key == KEYBOARD_BACK {
            self.devices.key_of(KEYBOARD, keymap::AC_BACK)
        } else {
            Some(key)
        };
        if let Some(code) = code {
            self.devices.emit(KEYBOARD, t, &[(EV_KEY, code, 1)]);
            self.devices.emit(KEYBOARD, t, &[(EV_KEY, code, 0)]);
        }
    }

    /// The Mac's screens stopped (`shown` false: its main display slept or
    /// its session locked) or started showing windows: the keyboard's
    /// System Sleep or System Wake Up, pressed and released, as a device's
    /// sleep and wake keys put Android to sleep and wake it
    /// (PhoneWindowManager's `KEYCODE_SLEEP`, `KEYCODE_WAKEUP`).
    pub fn screen_shown(&self, shown: bool, t: i64) {
        let usage = if shown {
            keymap::SYSTEM_WAKE_UP
        } else {
            keymap::SYSTEM_SLEEP
        };
        self.devices
            .set_open_key(KEYBOARD, Self::open_key(shown), Some((usage, t)));
    }

    /// The Mac's screens' state before the devices were made, with no
    /// reader to press a key for: a reader opening the keyboard while they
    /// show nothing gets System Sleep pressed (as each opening does).
    pub fn screen_at_start(&self, shown: bool) {
        self.devices
            .set_open_key(KEYBOARD, Self::open_key(shown), None);
    }

    /// The key a reader opening the keyboard gets while the Mac's screens
    /// are `shown` or not.
    fn open_key(shown: bool) -> Option<u32> {
        (!shown).then_some(keymap::SYSTEM_SLEEP)
    }

    /// A physical key with scan code `usage` down or up.
    fn set_key(&self, s: &mut Pointer, usage: u32, down: bool, t: i64) {
        let held = s.keys.iter().position(|&(u, _)| u == usage);
        let code = match (down, held) {
            (true, Some(_)) => return,
            (false, None) => return,
            (true, None) => match self.devices.key_of(KEYBOARD, usage) {
                Some(code) => {
                    s.keys.push((usage, code));
                    code
                }
                None => return,
            },
            // The key it went down as, whatever the keymap says now.
            (false, Some(i)) => s.keys.remove(i).1,
        };
        self.devices
            .emit(KEYBOARD, t, &[(EV_KEY, code, down as i32)]);
    }

    /// `keyDown:` (`repeat`: `isARepeat`) or `keyUp:` of virtual key `mac`,
    /// with `modifierFlags` `flags`.
    pub fn key(&self, mac: u16, down: bool, repeat: bool, flags: u64, t: i64) {
        if flags & COMMAND != 0 {
            // AppKit sends no keyUp: while Command is held: the down
            // presses and releases, and each repeat does again.
            if down {
                self.shortcut(mac, t);
            }
            return;
        }
        if down && flags & OPTION != 0 {
            let word = match mac {
                MAC_LEFT => Some(KEY_LEFT),
                MAC_RIGHT => Some(KEY_RIGHT),
                MAC_DELETE => Some(KEY_BACKSPACE),
                MAC_FORWARD_DELETE => Some(KEY_DELETE),
                _ => None,
            };
            // Each AppKit repeat does it again; its keyUp finds no key
            // down.
            if let Some(key) = word {
                return self.chord(&[KEY_LEFTCTRL], true, key, t);
            }
        }
        if repeat {
            return;
        }
        if let Some(usage) = keymap::usage(mac) {
            self.set_key(&mut self.state.lock().unwrap(), usage, down, t);
        }
    }

    /// Cmd with virtual key `mac`: Back, a Mac text shortcut, or Ctrl and
    /// the key.
    fn shortcut(&self, mac: u16, t: i64) {
        let (ctrl, key) = match mac {
            MAC_LEFT_BRACKET => return self.tap(KEYBOARD_BACK, t),
            MAC_LEFT => (false, KEY_HOME),
            MAC_RIGHT => (false, KEY_END),
            MAC_UP => (true, KEY_HOME),
            MAC_DOWN => (true, KEY_END),
            MAC_DELETE => {
                self.chord(&[KEY_LEFTSHIFT], false, KEY_HOME, t);
                return self.tap(KEY_BACKSPACE, t);
            }
            MAC_FORWARD_DELETE => {
                self.chord(&[KEY_LEFTSHIFT], false, KEY_END, t);
                return self.tap(KEY_DELETE, t);
            }
            _ => match keymap::linux_key(mac) {
                Some(k) => (true, k),
                None => return,
            },
        };
        let mods: &[u16] = if ctrl { &[KEY_LEFTCTRL] } else { &[] };
        self.chord(mods, false, key, t);
    }

    /// Press and release `key` with modifiers `mods` (left ones) down,
    /// pressing only those not held on the Mac already (either side);
    /// `lift_alt` releases the Alts held meanwhile.
    fn chord(&self, mods: &[u16], lift_alt: bool, key: u16, t: i64) {
        let held: Vec<u16> = self
            .state
            .lock()
            .unwrap()
            .keys
            .iter()
            .map(|k| k.1)
            .collect();
        let right = |m: u16| match m {
            KEY_LEFTCTRL => KEY_RIGHTCTRL,
            KEY_LEFTSHIFT => KEY_RIGHTSHIFT,
            _ => m,
        };
        let press: Vec<u16> = mods
            .iter()
            .copied()
            .filter(|&m| !held.contains(&m) && !held.contains(&right(m)))
            .collect();
        let lift: Vec<u16> = held
            .into_iter()
            .filter(|&k| lift_alt && (k == KEY_LEFTALT || k == KEY_RIGHTALT))
            .collect();
        let emit = |k: u16, v: i32| self.devices.emit(KEYBOARD, t, &[(EV_KEY, k, v)]);
        lift.iter().for_each(|&k| emit(k, 0));
        press.iter().for_each(|&k| emit(k, 1));
        self.tap(key, t);
        press.iter().rev().for_each(|&k| emit(k, 0));
        lift.iter().for_each(|&k| emit(k, 1));
    }

    /// `flagsChanged:` for virtual key `mac` with `modifierFlags` `flags`.
    /// Command is the shortcut key and stays on the Mac.
    pub fn flags_changed(&self, mac: u16, flags: u64, t: i64) {
        let (Some(m), Some(usage)) = (keymap::modifier(mac, flags), keymap::usage(mac)) else {
            return;
        };
        if matches!(keymap::linux_key(mac), Some(KEY_LEFTMETA | KEY_RIGHTMETA)) {
            return;
        }
        let mut s = self.state.lock().unwrap();
        match m {
            Modifier::Held(down) => self.set_key(&mut s, usage, down, t),
            Modifier::Locked(locked) => {
                // macOS also sends Caps Lock events for input-source switching.
                // Only a change of NSEventModifierFlagCapsLock toggles Android's
                // lock, with an EV_KEY press/release as on a Linux keyboard.
                if s.caps_lock == locked {
                    return;
                }
                s.caps_lock = locked;
                self.set_key(&mut s, usage, true, t);
                self.set_key(&mut s, usage, false, t);
            }
        }
    }

    pub fn devices(&self) -> &Devices {
        &self.devices
    }

    /// Remove the devices ([`Devices::close`]).
    pub fn close(&self) {
        self.devices.close();
    }

    /// The window lost the keyboard or the mouse: lift the fingers, release
    /// every key and button, so nothing stays down in the guest.
    pub fn release_all(&self, t: i64) {
        let mut s = self.state.lock().unwrap();
        if s.touching {
            s.touching = false;
            self.lift(t);
        }
        if s.pinch.take().is_some() {
            self.lift_two(t);
        }
        for (_, code) in std::mem::take(&mut s.keys) {
            self.devices.emit(KEYBOARD, t, &[(EV_KEY, code, 0)]);
        }
        for b in std::mem::take(&mut s.buttons) {
            self.devices.emit(MOUSE, t, &[(EV_KEY, b.code(), 0)]);
        }
    }
}

/// Back, for [`Input::tap`]: the keyboard's key for AC Back.
const KEYBOARD_BACK: u16 = u16::MAX;

fn next_id(s: &mut Pointer) -> i32 {
    let id = s.next_tracking_id;
    s.next_tracking_id = (id + 1) & 0xffff;
    id
}

/// `units` scroll units more on `axis`: the `_HI_RES` value and the whole
/// units to send now.
fn units(s: &mut Pointer, axis: usize, units: f64) -> (i32, i32) {
    let hi_res = units * 120.0 + s.hi_res_rest[axis];
    let whole_hi_res = hi_res.trunc();
    s.hi_res_rest[axis] = hi_res - whole_hi_res;
    let hi_res = whole_hi_res as i32;
    let total = s.unit_rest[axis] + hi_res;
    let whole = total / 120;
    s.unit_rest[axis] = total - whole * 120;
    (hi_res, whole)
}

/// The two fingers of a pinch, kept inside its area.
fn fingers(p: &Pinch) -> [(i32, i32); 2] {
    let (r, a) = (p.span / 2.0, p.angle);
    let (ox, oy) = (r * a.cos(), -r * a.sin());
    let [l, top, right, bottom] = p.area;
    let at = |x: f64, y: f64| {
        (
            x.clamp(l, right - 1.0).round() as i32,
            y.clamp(top, bottom - 1.0).round() as i32,
        )
    };
    [
        at(p.center.0 - ox, p.center.1 - oy),
        at(p.center.0 + ox, p.center.1 + oy),
    ]
}

#[cfg(test)]
mod tests;
