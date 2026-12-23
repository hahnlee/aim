use super::*;

#[test]
fn input_uevent_bitmaps_and_identity() {
    assert_eq!(bitmap(&[0; 96]), "0");
    let mut bits = [0; 32];
    bits[0] = 1;
    bits[16] = 0xab;
    assert_eq!(bitmap(&bits), "ab 0 1");
    let mut d = Descriptor {
        index: 7,
        id: [6, 0xabcd, 0x1234, 1],
        ..Default::default()
    };
    d.name[..5].copy_from_slice(b"test\0");
    d.props[0] = 2;
    d.bits.ev[0] = (1 << EV_SYN) | (1 << EV_KEY);
    d.bits.key[30 / 8] |= 1 << (30 % 8);
    d.bits.key[0x120 / 8] |= 1 << (0x120 % 8);
    let dev = input_device(&d);
    assert_eq!(dev.devpath, "/devices/virtual/input/input7");
    assert_eq!(dev.subsystem, "input");
    assert_eq!(
        dev.env,
        [
            "PRODUCT=6/abcd/1234/1",
            "NAME=\"test\"",
            "PROP=2",
            "EV=3",
            "KEY=100000000 0 0 0 40000000",
            "MODALIAS=input:b0006vABCDp1234e0001-e0,1,k120,ramlsfw",
        ]
    );
    assert_eq!(
        event_device(7).env,
        ["MAJOR=13", "MINOR=71", "DEVNAME=input/event7"]
    );
}

#[test]
fn ioctl_numbers_are_linux() {
    // _IOC(dir, 'E', nr, size) as <linux/input.h> computes them.
    let ioc = |dir: u64, nr: u64, size: u64| (dir << 30) | (size << 16) | (0x45 << 8) | nr;
    assert_eq!(EVIOCGVERSION, ioc(IOC_READ, 0x01, 4));
    assert_eq!(EVIOCGID, ioc(IOC_READ, 0x02, 8));
    assert_eq!(EVIOCGREP, ioc(IOC_READ, 0x03, 8));
    assert_eq!(EVIOCSREP, ioc(IOC_WRITE, 0x03, 8));
    assert_eq!(EVIOCRMFF, ioc(IOC_WRITE, 0x81, 4));
    assert_eq!(EVIOCGEFFECTS, ioc(IOC_READ, 0x84, 4));
    assert_eq!(EVIOCGRAB, ioc(IOC_WRITE, 0x90, 4));
    assert_eq!(EVIOCREVOKE, ioc(IOC_WRITE, 0x91, 4));
    assert_eq!(EVIOCSCLOCKID, ioc(IOC_WRITE, 0xa0, 4));
    assert_eq!(EVIOCGKEYCODE, ioc(IOC_READ, 0x04, 8));
    assert_eq!(EVIOCGKEYCODE_V2, ioc(IOC_READ, 0x04, KEYMAP_ENTRY as u64));
    assert_eq!(EVIOCSKEYCODE, ioc(IOC_WRITE, 0x04, 8));
    assert_eq!(EVIOCSKEYCODE_V2, ioc(IOC_WRITE, 0x04, KEYMAP_ENTRY as u64));
    assert_eq!(EVIOCGMASK, ioc(IOC_READ, 0x92, 16));
    assert_eq!(EVIOCSMASK, ioc(IOC_WRITE, 0x93, 16));
}

#[test]
fn node_names() {
    assert_eq!(index_of("event12"), Some(12));
    assert_eq!(index_of("mice"), None);
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    as_device(&mut st, 2);
    // makedev(13, 66) in Darwin's encoding.
    assert_eq!(st.st_rdev as u32, (13 << 24) | 66);
    assert_eq!(st.st_mode & libc::S_IFMT, libc::S_IFCHR);
}

#[test]
fn description_reuses_one_connection() {
    use std::os::unix::net::UnixListener;
    if fdtab::isolated_kernel_test("sys::evdev::tests::description_reuses_one_connection") {
        return;
    }
    fdtab::install_storage_registrar().unwrap();
    // The devices' hotplug record goes beside their directory.
    let root = aim_paths::Scratch::new("ev-query");
    let dir = root.join("in");
    std::fs::create_dir_all(&dir).unwrap();
    let listener = UnixListener::bind(dir.join("event0")).unwrap();
    let server = std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        for value in 0..320 {
            let hello = wire::recv_record::<Hello>(s.as_fd()).unwrap().unwrap();
            assert_eq!((hello.version, hello.op), (VERSION, OP_DESCRIBE));
            let mut d = Descriptor::default();
            d.state.abs[0] = value;
            wire::send(s.as_fd(), wire::bytes(&d), None).unwrap();
        }
        assert!(wire::recv_record::<Hello>(s.as_fd()).unwrap().is_none());
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    });
    let mut query = Description::New;
    for value in 0..320 {
        assert_eq!(query.query(&dir, 0).unwrap().state.abs[0], value);
    }
    let Description::Connected(ref socket) = query else {
        panic!("no query connection")
    };
    let raw = socket.as_raw_fd();
    assert!(fdtab::is_hidden(raw));
    assert!(!fdtab::visible(raw));
    assert!(fdtab::pin_guest(raw).is_err());
    drop(query);
    assert_eq!(unsafe { libc::fcntl(raw, libc::F_GETFD) }, -1);
    server.join().unwrap();
}

#[test]
fn description_stays_current_and_removal_is_terminal() {
    use aim_host_display::input::{KEYBOARD, MOUSE, devices, server::Devices};
    // The devices' hotplug record goes beside their directory.
    let root = aim_paths::Scratch::new("ev-live");
    let dir = root.join("in");
    let devs = Devices::create(&dir, devices(100, 200, 160.0, 160.0)).unwrap();
    let mut query = Description::New;
    let start = std::time::Instant::now();
    for _ in 0..320 {
        describe(&dir, MOUSE).unwrap();
    }
    let old = start.elapsed();
    let start = std::time::Instant::now();
    for _ in 0..320 {
        query.query(&dir, MOUSE).unwrap();
    }
    println!(
        "320 descriptions: one-shot {old:?}, cached transport {:?}",
        start.elapsed()
    );
    // A cached session must survive the initial hello's five-second timeout.
    std::thread::sleep(Duration::from_millis(5100));
    devs.emit(MOUSE, 1, &[(EV_ABS, ABS_X, 42)]);
    assert_eq!(
        query.query(&dir, MOUSE).unwrap().state.abs[ABS_X as usize],
        42
    );
    let mut keys = Description::New;
    assert!(test_bit(&keys.query(&dir, KEYBOARD).unwrap().bits.key, 30));
    assert!(devs.remap(KEYBOARD, 0x70004, 44));
    let d = keys.query(&dir, KEYBOARD).unwrap();
    assert!(!test_bit(&d.bits.key, 30));
    assert!(test_bit(&d.bits.key, 44));
    devs.close();
    assert!(matches!(query.query(&dir, MOUSE), Err(r) if r == neg(ENODEV)));
    drop(devs);
    let _replacement = Devices::create(&dir, devices(100, 200, 160.0, 160.0)).unwrap();
    assert!(matches!(query.query(&dir, MOUSE), Err(r) if r == neg(ENODEV)));
    drop(_replacement);
}

/// `evdev_fasync`: FIOASYNC is the open file's O_ASYNC, events signal
/// the F_SETSIG owner with POLL_IN, and the device going away with
/// POLL_HUP (`evdev_hangup`); events still queued then are POLL_IN
/// first, as Linux signalled them as they came.
#[test]
fn o_async_signals_events_and_hangup() {
    if fdtab::isolated_kernel_test("sys::evdev::tests::o_async_signals_events_and_hangup") {
        return;
    }
    use super::super::fs::{fcntl, ioctl};
    use super::super::signal::take_process;
    use aim_host_display::input::{MOUSE, devices, server::Devices};
    const SIGRT: i32 = 44;
    fdtab::init();
    super::super::signal::install_host_handlers();
    // The devices' hotplug record goes beside their directory.
    let root = aim_paths::Scratch::new("ev-async");
    let dir = root.join("in");
    let devs = Devices::create(&dir, devices(100, 200, 160.0, 160.0)).unwrap();
    let node = dir.join(format!("event{MOUSE}"));
    let r = Resolved {
        host: std::ffi::CString::new(node.to_str().unwrap()).unwrap(),
        guest: format!("/dev/input/event{MOUSE}"),
        area: Area::Input,
        unlocked: false,
    };
    let fd = open(&r, 2).unwrap() as i32;
    assert!(fd >= 0);
    let pid = unsafe { libc::getpid() } as u64;
    assert_eq!(fcntl([fd as u64, 8, pid, 0, 0, 0]), 0);
    assert_eq!(fcntl([fd as u64, 10, SIGRT as u64, 0, 0, 0]), 0);
    let on = 1i32;
    assert_eq!(
        ioctl([fd as u64, 0x5452, &on as *const i32 as u64, 0, 0, 0]),
        0
    );
    assert_ne!(fcntl([fd as u64, 3, 0, 0, 0, 0]) & 0o20000, 0);
    let next = || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(info) = take_process(SIGRT) {
                assert_eq!(info.fields[1] as i32, fd);
                return (info.code, info.fields[0]);
            }
            assert!(std::time::Instant::now() < deadline, "no F_SETSIG signal");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    devs.emit(MOUSE, 1, &[(EV_ABS, ABS_X, 42)]);
    assert_eq!(next(), (1, 0x41));
    devs.emit(MOUSE, 1, &[(EV_ABS, ABS_X, 43)]);
    devs.close();
    let mut codes = vec![next()];
    if codes[0] == (1, 0x41) {
        codes.push(next());
    }
    assert_eq!(codes.last(), Some(&(6, 0x18)));
    fdtab::close_owned_guest(fd, false).unwrap();
    drop(devs);
}
