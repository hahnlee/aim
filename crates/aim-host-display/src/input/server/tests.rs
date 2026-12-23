use super::super::codes::*;
use super::super::*;
use super::*;

#[test]
fn hotplug_retains_lifetimes_and_stale_removal_once() {
    let root = aim_paths::Scratch::new("input-lifetime");
    let dir = root.join("input");
    let specs = || devices(100, 200, 160.0, 160.0);
    let devs = Devices::create(&dir, specs()).unwrap();
    let (at, records) = super::super::hotplug::read(&dir, 0).unwrap();
    assert_eq!(
        records
            .iter()
            .map(|(a, d)| (*a, d.index))
            .collect::<Vec<_>>(),
        [(true, 0), (true, 1), (true, 2)]
    );
    devs.close();
    devs.close();
    drop(devs);
    let devs = Devices::create(&dir, specs()).unwrap();
    // A server death releases the directory lock without calling close.
    devs.lock.lock().unwrap().take();
    assert!(remove_stale(&dir));
    assert!(remove_stale(&dir));
    drop(devs);
    let (end, records) = super::super::hotplug::read(&dir, at).unwrap();
    assert!(end > at);
    assert_eq!(
        records
            .iter()
            .map(|(a, d)| (*a, d.index))
            .collect::<Vec<_>>(),
        [
            (false, 0),
            (false, 1),
            (false, 2),
            (true, 0),
            (true, 1),
            (true, 2),
            (false, 0),
            (false, 1),
            (false, 2),
        ]
    );
    assert_eq!(records[0].1.name(), b"aim-touchscreen");
    assert!(super::super::hotplug::read(&dir, end).unwrap().1.is_empty());
}

fn open(dir: &Path, index: u32) -> (UnixStream, Descriptor) {
    let s = connect_in(dir, &format!("event{index}")).unwrap();
    let hello = Hello {
        version: VERSION,
        op: OP_OPEN,
        ..Default::default()
    };
    wire::send(s.as_fd(), wire::bytes(&hello), None).unwrap();
    let d = wire::recv_record::<Descriptor>(s.as_fd()).unwrap().unwrap();
    (s, d)
}

fn read_records(s: &mut UnixStream, n: usize) -> Vec<Record> {
    let mut v = vec![Record::default(); n];
    // SAFETY: `Record` is plain old data.
    let b = unsafe {
        std::slice::from_raw_parts_mut(v.as_mut_ptr().cast::<u8>(), n * size_of::<Record>())
    };
    s.read_exact(b).unwrap();
    v
}

/// Control request `op` to device `index`, with `payload`; the answer.
fn control(
    dir: &Path,
    index: u32,
    op: u32,
    client: u64,
    arg: u64,
    payload: &[u8],
) -> (i32, UnixStream) {
    let mut s = connect_in(dir, &format!("event{index}")).unwrap();
    let hello = Hello {
        version: VERSION,
        op,
        client,
        arg,
    };
    wire::send(s.as_fd(), wire::bytes(&hello), None).unwrap();
    if !payload.is_empty() {
        wire::send(s.as_fd(), payload, None).unwrap();
    }
    let mut r = [0u8; 4];
    s.read_exact(&mut r).unwrap();
    (i32::from_ne_bytes(r), s)
}

fn grab(dir: &Path, client: u64, on: bool) -> i32 {
    control(dir, TOUCHSCREEN, OP_GRAB, client, on as u64, &[]).0
}

fn keycode(dir: &Path, e: KeyEntry, set: bool) -> (i32, KeyEntry) {
    let (r, s) = control(dir, KEYBOARD, OP_KEYCODE, 0, set as u64, wire::bytes(&e));
    let got = if r == 0 {
        wire::recv_record::<KeyEntry>(s.as_fd()).unwrap().unwrap()
    } else {
        e
    };
    (r, got)
}

fn describe(dir: &Path, index: u32) -> Descriptor {
    let s = connect_in(dir, &format!("event{index}")).unwrap();
    let hello = Hello {
        version: VERSION,
        op: OP_DESCRIBE,
        ..Default::default()
    };
    wire::send(s.as_fd(), wire::bytes(&hello), None).unwrap();
    wire::recv_record::<Descriptor>(s.as_fd()).unwrap().unwrap()
}

#[test]
fn masks_axes_keymap_and_flush() {
    // The devices' hotplug record goes beside their directory.
    let root = aim_paths::Scratch::new("evdev-ctl");
    let dir = root.join("in");
    let devs = Devices::create(&dir, devices(100, 200, 160.0, 160.0)).unwrap();
    let (mut k, dk) = open(&dir, KEYBOARD);

    // A mask passing KEY_A alone: KEY_B's packet is not sent at all.
    let mut m = Mask::default();
    set_bit(&mut m.0, 30, true);
    let (r, s) = control(
        &dir,
        KEYBOARD,
        OP_MASK,
        dk.client,
        MASK_SET | EV_KEY as u64,
        wire::bytes(&m),
    );
    assert_eq!(r, 0);
    assert_eq!(wire::recv_record::<Mask>(s.as_fd()).unwrap().unwrap(), m);
    let (r, s) = control(&dir, KEYBOARD, OP_MASK, dk.client, EV_REL as u64, &[]);
    assert_eq!(r, 0);
    assert_eq!(
        wire::recv_record::<Mask>(s.as_fd()).unwrap().unwrap(),
        Mask([0xff; 96])
    );
    devs.emit(KEYBOARD, 1, &[(EV_KEY, 48, 1)]);
    devs.emit(KEYBOARD, 2, &[(EV_KEY, 48, 0), (EV_KEY, 30, 1)]);
    let got = read_records(&mut k, 2);
    assert_eq!(
        (got[0].code, got[0].value, got[1].code),
        (30, 1, SYN_REPORT)
    );
    // The device's state has KEY_B's changes all the same.
    devs.emit(KEYBOARD, 3, &[(EV_KEY, 48, 1)]);
    assert!(test_bit(&describe(&dir, KEYBOARD).state.key, 48));

    // The keymap: A's usage is KEY_A; remapped to KEY_Z it is Z, and
    // KEY_A (held) goes up, as the device no longer has it.
    let a = KeyEntry {
        scancode: 0x0007_0004,
        ..Default::default()
    };
    assert_eq!(keycode(&dir, a, false), (0, KeyEntry { keycode: 30, ..a }));
    let by_index = KeyEntry {
        by_index: 1,
        index: 0,
        ..Default::default()
    };
    assert_eq!(keycode(&dir, by_index, false).1.scancode, 0x0007_0004);
    assert_eq!(
        keycode(&dir, KeyEntry { scancode: 1, ..a }, false).0,
        -EINVAL
    );
    assert_eq!(
        keycode(
            &dir,
            KeyEntry {
                keycode: 0x300,
                ..a
            },
            true
        )
        .0,
        -EINVAL
    );
    assert_eq!(keycode(&dir, KeyEntry { keycode: 44, ..a }, true).0, 0);
    let got = read_records(&mut k, 2);
    assert_eq!((got[0].code, got[0].value), (30, 0));
    assert_eq!(devs.key_of(KEYBOARD, 0x0007_0004), Some(44));
    let d = describe(&dir, KEYBOARD);
    assert!(!test_bit(&d.bits.key, 30) && test_bit(&d.bits.key, 44));
    assert_eq!(keycode(&dir, a, false).1.keycode, 44);
    // The ISO keys, as the display server remaps them for an ISO
    // keyboard.
    for (usage, key) in keymap::ISO {
        assert!(devs.remap(KEYBOARD, usage, key));
    }
    assert_eq!(devs.key_of(KEYBOARD, 0x0007_0064), Some(41));
    assert_eq!(devs.key_of(KEYBOARD, 0x0007_0035), Some(86));
    assert!(!devs.remap(KEYBOARD, 0x1234, 30));
    // Devices without a keymap have none.
    let (r, _) = control(&dir, TOUCHSCREEN, OP_KEYCODE, 0, 0, wire::bytes(&a));
    assert_eq!(r, -EINVAL);

    // An axis for every open file; the slot count cannot change.
    let info = AbsInfo {
        value: 7,
        minimum: 0,
        maximum: 49,
        resolution: 3,
        ..Default::default()
    };
    let (r, _) = control(&dir, MOUSE, OP_SET_ABS, 0, ABS_X as u64, wire::bytes(&info));
    assert_eq!(r, 0);
    let d = describe(&dir, MOUSE);
    assert_eq!(
        (
            d.absinfo[ABS_X as usize].maximum,
            d.state.abs[ABS_X as usize]
        ),
        (49, 7)
    );
    let (r, _) = control(
        &dir,
        TOUCHSCREEN,
        OP_SET_ABS,
        0,
        ABS_MT_SLOT as u64,
        wire::bytes(&info),
    );
    assert_eq!(r, -EINVAL);
    let (r, _) = control(
        &dir,
        KEYBOARD,
        OP_SET_ABS,
        0,
        ABS_X as u64,
        wire::bytes(&info),
    );
    assert_eq!(r, -EINVAL);

    // A flush: its record, then SYN_DROPPED.
    let (r, _) = control(&dir, KEYBOARD, OP_FLUSH, dk.client, 0, &[]);
    assert_eq!(r, 0);
    let got = read_records(&mut k, 2);
    assert_eq!(
        (got[0].kind, got[1].kind, got[1].code),
        (FLUSH, EV_SYN, SYN_DROPPED)
    );

    // A live server's nodes are not stale.
    assert!(!remove_stale(&dir));
    drop(devs);
}

#[test]
fn stale_nodes_go() {
    let dir = aim_paths::Scratch::new("evdev-stale");
    std::fs::write(dir.join("event0"), b"").unwrap();
    assert!(remove_stale(&dir));
    assert!(!dir.join("event0").exists());
}

#[test]
fn packets_state_and_grab() {
    let root = aim_paths::Scratch::new("evdev");
    let dir = root.join("in");
    let devs = Devices::create(&dir, devices(100, 200, 160.0, 160.0)).unwrap();
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["event0", "event1", "event2"]);

    let (mut a, da) = open(&dir, TOUCHSCREEN);
    assert_eq!(da.name(), b"aim-touchscreen");
    devs.emit(TOUCHSCREEN, 7, &[(EV_KEY, BTN_TOUCH, 1), (EV_KEY, 30, 1)]);
    // Nothing changes: no packet at all.
    devs.emit(TOUCHSCREEN, 8, &[(EV_KEY, BTN_TOUCH, 1)]);
    devs.emit(TOUCHSCREEN, 9, &[(EV_ABS, ABS_MT_POSITION_X, 5)]);
    let got = read_records(&mut a, 4);
    let kinds: Vec<(u16, u16, i32, i64)> = got
        .iter()
        .map(|r| (r.kind, r.code, r.value, r.time_ns))
        .collect();
    assert_eq!(
        kinds,
        [
            (EV_KEY, BTN_TOUCH, 1, 7),
            (EV_SYN, SYN_REPORT, 0, 7),
            (EV_ABS, ABS_MT_POSITION_X, 5, 9),
            (EV_SYN, SYN_REPORT, 0, 9)
        ]
    );

    // A later client starts from the current state.
    let (mut b, db) = open(&dir, TOUCHSCREEN);
    assert!(test_bit(&db.state.key, BTN_TOUCH));
    assert_eq!(db.state.mt_value(0, ABS_MT_POSITION_X), 5);

    // A grab keeps the others' events.
    assert_eq!(grab(&dir, db.client, true), 0);
    assert_eq!(grab(&dir, da.client, true), -EBUSY);
    devs.emit(TOUCHSCREEN, 10, &[(EV_KEY, BTN_TOUCH, 0)]);
    assert_eq!(read_records(&mut b, 2)[0].value, 0);
    assert_eq!(grab(&dir, da.client, false), -EINVAL);
    assert_eq!(grab(&dir, db.client, false), 0);

    // Writes are injected, through the same rules.
    let inj = [
        Record {
            kind: EV_ABS,
            code: ABS_MT_POSITION_Y,
            value: 3,
            ..Default::default()
        },
        Record {
            kind: EV_SYN,
            code: SYN_REPORT,
            ..Default::default()
        },
    ];
    b.write_all(record_bytes(&inj)).unwrap();
    let got = read_records(&mut a, 2);
    assert_eq!((got[0].code, got[0].value), (ABS_MT_POSITION_Y, 3));

    drop(devs);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    let mut rest = Vec::new();
    a.read_to_end(&mut rest).unwrap();
}
