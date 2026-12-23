use super::super::{Descriptor, Hello, OP_OPEN, Record, VERSION, connect_in, devices};
use super::*;
use crate::wire;
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;

/// A test's input directory, removed with its scratch root (which
/// also holds the devices' hotplug record) after the test.
struct Dir {
    path: std::path::PathBuf,
    _root: aim_paths::Scratch,
}
impl std::ops::Deref for Dir {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.path
    }
}

/// The input of a test, dropped before its directory.
fn setup(name: &str) -> (Dir, Input) {
    let root = aim_paths::Scratch::new(name);
    let dir = Dir {
        path: root.join("in"),
        _root: root,
    };
    let input = Input::new(
        Devices::create(&dir, devices(100, 200, 254.0, 254.0)).unwrap(),
        100,
        200,
        254.0,
        320,
    );
    (dir, input)
}

fn open(dir: &std::path::Path, index: u32) -> UnixStream {
    let k = connect_in(dir, &format!("event{index}")).unwrap();
    k.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let hello = Hello {
        version: VERSION,
        op: OP_OPEN,
        ..Default::default()
    };
    wire::send(k.as_fd(), wire::bytes(&hello), None).unwrap();
    wire::recv_record::<Descriptor>(k.as_fd()).unwrap().unwrap();
    k
}

/// `n` records, as (type, code, value), reports left out.
fn read(k: &mut UnixStream, n: usize) -> Vec<(u16, u16, i32)> {
    let mut v = vec![Record::default(); n];
    // SAFETY: `Record` is plain old data.
    let b = unsafe {
        std::slice::from_raw_parts_mut(v.as_mut_ptr().cast::<u8>(), n * size_of::<Record>())
    };
    let mut got = 0;
    while got < b.len() {
        match k.read(&mut b[got..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => got += n,
        }
    }
    v.truncate(got / size_of::<Record>());
    v.iter()
        .filter(|r| r.kind != EV_SYN)
        .map(|r| (r.kind, r.code, r.value))
        .collect()
}

fn keys(k: &mut UnixStream, n: usize) -> Vec<(u16, i32)> {
    read(k, n).into_iter().map(|(_, c, v)| (c, v)).collect()
}

#[test]
fn screens_press_the_keyboard_sleep_and_wake_keys() {
    let (dir, input) = setup("screens");
    let mut k = open(&dir, KEYBOARD);
    input.screen_shown(false, 1);
    input.screen_shown(true, 2);
    assert_eq!(
        keys(&mut k, 8),
        [
            (KEY_SLEEP, 1),
            (KEY_SLEEP, 0),
            (KEY_WAKEUP, 1),
            (KEY_WAKEUP, 0)
        ]
    );
    input.close();
}

/// A press with no reader is lost, so a reader opening the keyboard
/// while the screens show nothing gets System Sleep: at start, as after
/// a change; while they show windows it gets nothing.
#[test]
fn a_reader_opening_while_hidden_gets_sleep() {
    let (dir, input) = setup("screens-open");
    input.screen_at_start(false);
    let mut k = open(&dir, KEYBOARD);
    assert_eq!(keys(&mut k, 4), [(KEY_SLEEP, 1), (KEY_SLEEP, 0)]);
    input.screen_shown(true, 1);
    assert_eq!(keys(&mut k, 4), [(KEY_WAKEUP, 1), (KEY_WAKEUP, 0)]);
    let mut shown = open(&dir, KEYBOARD);
    shown
        .set_read_timeout(Some(std::time::Duration::from_millis(100)))
        .unwrap();
    assert!(keys(&mut shown, 2).is_empty());
    input.screen_shown(false, 2);
    let mut late = open(&dir, KEYBOARD);
    assert_eq!(keys(&mut late, 4), [(KEY_SLEEP, 1), (KEY_SLEEP, 0)]);
    input.close();
}

/// A reader that has opened the keyboard gets the press for the state
/// it opened in before any change's press, whichever state that is.
#[test]
fn a_reader_opening_as_the_screens_change_gets_them_in_order() {
    for shown in [true, false] {
        for i in 0..20 {
            let (dir, input) = setup(&format!("screens-race-{shown}-{i}"));
            input.screen_at_start(shown);
            let mut k = open(&dir, KEYBOARD);
            input.screen_shown(!shown, 1);
            input.screen_shown(shown, 2);
            let (first, second) = if shown {
                (KEY_SLEEP, KEY_WAKEUP)
            } else {
                (KEY_WAKEUP, KEY_SLEEP)
            };
            let mut want = vec![(first, 1), (first, 0), (second, 1), (second, 0)];
            if !shown {
                want.splice(0..0, [(KEY_SLEEP, 1), (KEY_SLEEP, 0)]);
            }
            assert_eq!(keys(&mut k, 2 * want.len()), want);
            input.close();
        }
    }
}

#[test]
fn back_from_the_shortcut_the_button_and_a_swipe() {
    let (dir, input) = setup("back");
    let mut k = open(&dir, KEYBOARD);
    // Cmd+[ is Back, pressed and released at its down; [ alone is [.
    input.key(0x21, true, false, COMMAND, 1);
    input.key(0x21, false, false, COMMAND, 2);
    input.key(0x21, true, false, 0, 3);
    input.key(0x21, false, false, 0, 4);
    assert_eq!(
        keys(&mut k, 8),
        [(KEY_BACK, 1), (KEY_BACK, 0), (26, 1), (26, 0)]
    );

    // A swipe to the right is Back once and does not scroll; a mostly
    // vertical one, or one to the left, scrolls.
    let mut m = open(&dir, MOUSE);
    let swipe = |phase, fx, fy| Scroll {
        x: 10.0,
        y: 20.0,
        dx: fx * 2.0,
        dy: fy * 2.0,
        precise: true,
        swipe: Some((phase, fx, fy)),
        ..Default::default()
    };
    input.scroll(swipe(Gesture::Began, 10.0, 0.0), 8);
    for _ in 0..10 {
        input.scroll(swipe(Gesture::Changed, 20.0, 2.0), 9);
    }
    input.scroll(swipe(Gesture::Ended, 0.0, 0.0), 10);
    // Its momentum does not scroll either.
    let momentum = Scroll {
        dx: 100.0,
        precise: true,
        momentum: true,
        ..Default::default()
    };
    input.scroll(momentum, 10);
    input.scroll(swipe(Gesture::Began, 0.0, 0.0), 11);
    input.scroll(swipe(Gesture::Changed, -64.0, 0.0), 12);
    input.scroll(swipe(Gesture::Changed, 200.0, 0.0), 12);
    input.scroll(swipe(Gesture::Ended, 0.0, 0.0), 13);
    assert_eq!(keys(&mut k, 4), [(KEY_BACK, 1), (KEY_BACK, 0)]);
    // The leftward gesture scrolled: its fingers moved 64 points, the
    // content 128 pixels left: a unit to the right.
    assert_eq!(
        read(&mut m, 6),
        [
            (EV_KEY, BTN_TOOL_MOUSE, 1),
            (EV_ABS, ABS_X, 10),
            (EV_ABS, ABS_Y, 20),
            (EV_REL, REL_HWHEEL, 1),
            (EV_REL, REL_HWHEEL_HI_RES, 120),
        ]
    );
    input.close();
}

#[test]
fn command_is_ctrl() {
    let (dir, input) = setup("cmd");
    let mut k = open(&dir, KEYBOARD);
    // Command alone does not reach Android.
    input.flags_changed(0x37, COMMAND | 0x08, 1);
    // Cmd+C, and its repeat: Ctrl+C each time.
    input.key(0x08, true, false, COMMAND, 2);
    input.key(0x08, true, true, COMMAND, 3);
    input.key(0x08, false, false, COMMAND, 4);
    // Cmd+Left is Home, Cmd+Down Ctrl+End.
    input.key(0x7b, true, false, COMMAND, 5);
    input.key(0x7d, true, false, COMMAND, 6);
    input.flags_changed(0x37, 0, 7);
    assert_eq!(
        keys(&mut k, 28),
        [
            (KEY_LEFTCTRL, 1),
            (46, 1),
            (46, 0),
            (KEY_LEFTCTRL, 0),
            (KEY_LEFTCTRL, 1),
            (46, 1),
            (46, 0),
            (KEY_LEFTCTRL, 0),
            (KEY_HOME, 1),
            (KEY_HOME, 0),
            (KEY_LEFTCTRL, 1),
            (KEY_END, 1),
            (KEY_END, 0),
            (KEY_LEFTCTRL, 0),
        ]
    );
    // A Ctrl held on the Mac stays down through Cmd+V.
    input.flags_changed(0x3b, 1 << 18 | 0x01, 8);
    input.key(0x09, true, false, COMMAND | 1 << 18, 9);
    assert_eq!(keys(&mut k, 6), [(KEY_LEFTCTRL, 1), (47, 1), (47, 0)]);
    input.close();
}

#[test]
fn caps_lock_follows_the_lock_flag_not_input_source_switches() {
    let (dir, input) = setup("caps");
    let mut k = open(&dir, KEYBOARD);
    let caps = 1 << 16;
    // A source switch without a lock change must not toggle Android.
    input.flags_changed(0x39, 0, 1);
    input.flags_changed(0x39, 0, 2);
    input.flags_changed(0x39, caps, 3);
    input.flags_changed(0x39, caps, 4);
    // Losing focus releases held keys, not the lock state.
    input.release_all(5);
    input.flags_changed(0x39, caps, 6);
    input.flags_changed(0x39, 0, 7);
    input.flags_changed(0x39, 0, 8);
    // A sentinel makes any unwanted Caps Lock events visible in the read.
    input.key(0x00, true, false, 0, 9);
    input.release_all(10);
    assert_eq!(
        keys(&mut k, 12),
        [(58, 1), (58, 0), (58, 1), (58, 0), (30, 1), (30, 0)]
    );
    input.close();
}

#[test]
fn mac_text_shortcuts() {
    let (dir, input) = setup("text");
    let mut k = open(&dir, KEYBOARD);
    let option = OPTION | 0x20;
    let shift = 1 << 17 | 0x02;
    // Option+Left is Ctrl+Left, with Alt lifted meanwhile; its repeat
    // does it again and its keyUp sends nothing.
    input.flags_changed(0x3a, option, 1);
    input.key(0x7b, true, false, option, 2);
    input.key(0x7b, true, true, option, 3);
    input.key(0x7b, false, false, option, 4);
    let word = |key| {
        [
            (KEY_LEFTALT, 0),
            (KEY_LEFTCTRL, 1),
            (key, 1),
            (key, 0),
            (KEY_LEFTCTRL, 0),
            (KEY_LEFTALT, 1),
        ]
    };
    assert_eq!(keys(&mut k, 2), [(KEY_LEFTALT, 1)]);
    assert_eq!(keys(&mut k, 24), [word(KEY_LEFT), word(KEY_LEFT)].concat());
    // Option+Delete deletes a word: Ctrl+Backspace; Option+Shift+Right
    // selects one: Shift stays down.
    input.key(0x33, true, false, option, 5);
    input.flags_changed(0x38, option | shift, 6);
    input.key(0x7c, true, false, option | shift, 7);
    input.flags_changed(0x38, option, 8);
    input.flags_changed(0x3a, 0, 9);
    assert_eq!(
        keys(&mut k, 30),
        [
            &word(KEY_BACKSPACE)[..],
            &[(KEY_LEFTSHIFT, 1)],
            &word(KEY_RIGHT),
            &[(KEY_LEFTSHIFT, 0), (KEY_LEFTALT, 0)],
        ]
        .concat()
    );
    // Cmd+Delete deletes to the line's start, Cmd+Forward Delete to
    // its end.
    input.key(0x33, true, false, COMMAND, 10);
    input.key(0x75, true, false, COMMAND, 11);
    assert_eq!(
        keys(&mut k, 24),
        [
            (KEY_LEFTSHIFT, 1),
            (KEY_HOME, 1),
            (KEY_HOME, 0),
            (KEY_LEFTSHIFT, 0),
            (KEY_BACKSPACE, 1),
            (KEY_BACKSPACE, 0),
            (KEY_LEFTSHIFT, 1),
            (KEY_END, 1),
            (KEY_END, 0),
            (KEY_LEFTSHIFT, 0),
            (KEY_DELETE, 1),
            (KEY_DELETE, 0),
        ]
    );
    // Cmd+Shift+Left and Up select to the line's and the text's start:
    // Shift+Home and Ctrl+Shift+Home, Shift held from the Mac.
    input.flags_changed(0x38, shift, 12);
    input.key(0x7b, true, false, COMMAND | shift, 13);
    input.key(0x7e, true, false, COMMAND | shift, 14);
    input.flags_changed(0x38, 0, 15);
    assert_eq!(
        keys(&mut k, 16),
        [
            (KEY_LEFTSHIFT, 1),
            (KEY_HOME, 1),
            (KEY_HOME, 0),
            (KEY_LEFTCTRL, 1),
            (KEY_HOME, 1),
            (KEY_HOME, 0),
            (KEY_LEFTCTRL, 0),
            (KEY_LEFTSHIFT, 0),
        ]
    );
    input.close();
}

#[test]
fn mouse_hovers_clicks_and_scrolls_where_the_pointer_is() {
    let (dir, input) = setup("mouse");
    let mut m = open(&dir, MOUSE);
    input.hover(30.4, 40.6, 1);
    // The right button, and the back button, which Android turns into
    // Back (BUTTON_BACK).
    input.button(Button::Right, true, 31.0, 40.0, 2);
    input.button(Button::Right, false, 31.0, 40.0, 3);
    input.button(Button::Back, true, 31.0, 40.0, 3);
    input.button(Button::Back, false, 31.0, 40.0, 3);
    // A wheel line; a trackpad's pixels, both axes.
    let wheel = Scroll {
        x: 31.0,
        y: 40.0,
        dy: 1.0,
        ..Default::default()
    };
    input.scroll(wheel, 4);
    let pad = Scroll {
        x: 31.0,
        y: 40.0,
        dx: 64.0,
        dy: -32.0,
        precise: true,
        ..Default::default()
    };
    input.scroll(pad, 5);
    input.leave(6);
    assert_eq!(
        read(&mut m, 21),
        [
            (EV_KEY, BTN_TOOL_MOUSE, 1),
            (EV_ABS, ABS_X, 30),
            (EV_ABS, ABS_Y, 40),
            (EV_ABS, ABS_X, 31),
            (EV_KEY, BTN_RIGHT, 1),
            (EV_KEY, BTN_RIGHT, 0),
            (EV_KEY, BTN_SIDE, 1),
            (EV_KEY, BTN_SIDE, 0),
            (EV_REL, REL_WHEEL, 1),
            (EV_REL, REL_WHEEL_HI_RES, 120),
            // Half a unit left, a quarter down: no whole units yet.
            (EV_REL, REL_WHEEL_HI_RES, -30),
            (EV_REL, REL_HWHEEL_HI_RES, -60),
            (EV_KEY, BTN_TOOL_MOUSE, 0),
        ]
    );
    input.close();
}

#[test]
fn pinch_is_two_fingers_on_the_pointer() {
    let (dir, input) = setup("pinch");
    let mut t = open(&dir, TOUCHSCREEN);
    let area = input.display();
    input.twist(Twist::Magnify(0.0), Gesture::Began, 50.0, 100.0, area, 1);
    // 40 mm at 10 px/mm: 400 px, clamped to the 100 px wide display.
    input.twist(Twist::Rotate(0.0), Gesture::Began, 50.0, 100.0, area, 2);
    input.twist(Twist::Magnify(-0.9), Gesture::Changed, 0.0, 0.0, area, 3);
    input.twist(Twist::Rotate(90.0), Gesture::Changed, 0.0, 0.0, area, 4);
    input.twist(Twist::Magnify(0.0), Gesture::Ended, 0.0, 0.0, area, 5);
    input.twist(Twist::Rotate(0.0), Gesture::Ended, 0.0, 0.0, area, 6);
    let got = read(&mut t, 26);
    // The first finger's X is the slot's 0 already: not sent again.
    assert_eq!(
        got[..7],
        [
            (EV_ABS, ABS_MT_TRACKING_ID, 0),
            (EV_ABS, ABS_MT_POSITION_Y, 100),
            (EV_ABS, ABS_MT_SLOT, 1),
            (EV_ABS, ABS_MT_TRACKING_ID, 1),
            (EV_ABS, ABS_MT_POSITION_X, 99),
            (EV_ABS, ABS_MT_POSITION_Y, 100),
            (EV_KEY, BTN_TOUCH, 1),
        ]
    );
    // Closer, but not closer than 8 mm: 10 to 90.
    assert_eq!(
        got[7..11],
        [
            (EV_ABS, ABS_MT_SLOT, 0),
            (EV_ABS, ABS_MT_POSITION_X, 10),
            (EV_ABS, ABS_MT_SLOT, 1),
            (EV_ABS, ABS_MT_POSITION_X, 90),
        ]
    );
    // Turned a quarter: one above the other.
    assert_eq!(
        got[11..17],
        [
            (EV_ABS, ABS_MT_SLOT, 0),
            (EV_ABS, ABS_MT_POSITION_X, 50),
            (EV_ABS, ABS_MT_POSITION_Y, 140),
            (EV_ABS, ABS_MT_SLOT, 1),
            (EV_ABS, ABS_MT_POSITION_X, 50),
            (EV_ABS, ABS_MT_POSITION_Y, 60),
        ]
    );
    // Both gestures over: the fingers lift.
    assert_eq!(
        got[17..],
        [
            (EV_ABS, ABS_MT_SLOT, 0),
            (EV_ABS, ABS_MT_TRACKING_ID, -1),
            (EV_ABS, ABS_MT_SLOT, 1),
            (EV_ABS, ABS_MT_TRACKING_ID, -1),
            (EV_KEY, BTN_TOUCH, 0),
        ]
    );
    input.close();
}

#[test]
fn smart_zoom_is_a_double_tap() {
    let (dir, input) = setup("zoom");
    let mut t = open(&dir, TOUCHSCREEN);
    let taps = double_tap(1_000_000_000);
    let ms = |i: usize, j: usize| (taps[j].1 - taps[i].1) / 1_000_000;
    // Two taps shorter than TAP_TIMEOUT, the second down within the
    // double tap window, ending at the gesture's time.
    assert!(ms(0, 1) < 100 && ms(2, 3) < 100);
    assert!((40..=300).contains(&ms(1, 2)));
    assert_eq!(taps[3].1, 1_000_000_000);
    for (phase, at) in taps {
        input.pointer(phase, 25.0, 50.0, 50.0, 100.0, at);
    }
    let down = |id| {
        [
            (EV_ABS, ABS_MT_TRACKING_ID, id),
            (EV_ABS, ABS_MT_POSITION_X, 50),
            (EV_ABS, ABS_MT_POSITION_Y, 100),
            (EV_KEY, BTN_TOUCH, 1),
        ]
    };
    let up = [(EV_ABS, ABS_MT_TRACKING_ID, -1), (EV_KEY, BTN_TOUCH, 0)];
    // The second tap's position is unchanged: not sent again.
    assert_eq!(
        read(&mut t, 13),
        [&down(0)[..], &up, &down(1)[..1], &down(1)[3..], &up].concat()
    );
    input.close();
}

#[test]
fn view_points_map_to_display_pixels() {
    // A 1080x1920 display in a 540x960 point view (backing scale 2):
    // a point is two pixels, and y flips.
    assert_eq!(
        to_display(0.0, 960.0, 540.0, 960.0, 1080, 1920),
        Some((0, 0))
    );
    assert_eq!(
        to_display(270.0, 480.0, 540.0, 960.0, 1080, 1920),
        Some((540, 960))
    );
    assert_eq!(
        to_display(539.9, 0.1, 540.0, 960.0, 1080, 1920),
        Some((1079, 1919))
    );
    // The window made wider: the picture is centered with bars at the
    // sides, and a press on a bar is outside.
    assert_eq!(
        to_display(370.0, 480.0, 740.0, 960.0, 1080, 1920),
        Some((540, 960))
    );
    assert_eq!(to_display(50.0, 480.0, 740.0, 960.0, 1080, 1920), None);
    assert_eq!(
        to_display_clamped(50.0, 1000.0, 740.0, 960.0, 1080, 1920),
        Some((0, 0))
    );
    // Scaled down to half: a point is four pixels.
    assert_eq!(
        to_display(135.0, 240.0, 270.0, 480.0, 1080, 1920),
        Some((540, 960))
    );
    assert_eq!(to_display(1.0, 1.0, 0.0, 0.0, 1080, 1920), None);
}
