//! Input devices and uevents.

use super::*;

/// The evdev devices of a display server (`linux-run --display`), with
/// KEY_A held on its keyboard.
#[test]
fn evdev() {
    use aim_host_display::input::{KEYBOARD, device_dir, devices, server::Devices};
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_evdev");
    let prog = g.build(&clang, "t_evdev");
    let socket = g.runtime.join("display.sock");
    let devs = Devices::create(&device_dir(&socket), devices(1080, 1920, 254.0, 254.0)).unwrap();
    devs.emit(KEYBOARD, aim_host_display::monotonic_ns(), &[(1, 30, 1)]);
    let (ok, out) = g.run(&["--display", socket.to_str().unwrap(), &prog]);
    println!("{out}");
    assert!(ok && out.contains("PASS"), "t_evdev failed:\n{out}");
}

/// Caps Lock follows AppKit's lock flag, including input-source switching
/// and focus loss, through the guest's evdev ABI.
#[test]
fn capslock() {
    use aim_host_display::input::{device_dir, devices, server::Devices, translate::Input};
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_capslock");
    let prog = g.build(&clang, "t_capslock");
    let socket = g.runtime.join("display.sock");
    let devs = Devices::create(&device_dir(&socket), devices(1080, 1920, 254.0, 254.0)).unwrap();
    let input = Input::new(devs, 1080, 1920, 254.0, 320);
    let (mut host, guest) = UnixStream::pair().unwrap();
    host.set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let controller = std::thread::spawn(move || {
        let mut step = [0];
        let mut steps = Vec::new();
        while host.read(&mut step).unwrap() == 1 {
            let n = step[0];
            assert!(n < 7);
            steps.push(n);
            let t = aim_host_display::monotonic_ns();
            if n == 4 {
                input.release_all(t);
            }
            let flags = if (2..=4).contains(&n) { 1 << 16 } else { 0 };
            input.flags_changed(0x39, flags, t);
            // Bound each step's stream with an ordinary key so extra lock
            // events fail deterministically, without a timing-based absence check.
            input.key(0x00, true, false, flags, t);
            input.key(0x00, false, false, flags, t);
            host.write_all(&step).unwrap();
        }
        input.close();
        steps
    });
    let (ok, out) = g.run_with(
        &["--display", socket.to_str().unwrap(), &prog],
        vec![guest.into()],
    );
    let steps = controller.join().unwrap();
    println!("{out}");
    assert!(ok && out.contains("PASS"), "t_capslock failed:\n{out}");
    assert_eq!(steps, [0, 1, 2, 3, 4, 5, 6]);
}

/// The original EventHub (libinputreader.so) opens and classifies the
/// devices with the derived image's `.idc` files and reads their events.
#[test]
fn eventhub() {
    use aim_host_display::input::{device_dir, devices, server::Devices};
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_eventhub");
    let prog = g.build(&clang, "t_eventhub");
    let idc = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../image/vendor/usr/idc");
    for name in ["aim-touchscreen", "aim-keyboard", "aim-mouse"] {
        g.map(
            &format!("/vendor/usr/idc/{name}.idc"),
            &idc.join(format!("{name}.idc")),
        );
    }
    let socket = g.runtime.join("display.sock");
    let _devs = Devices::create(&device_dir(&socket), devices(1080, 1920, 254.0, 254.0)).unwrap();
    let (ok, out) = g.run(&["--display", socket.to_str().unwrap(), &prog]);
    println!("{out}");
    assert!(ok && out.contains("PASS"), "t_eventhub failed:\n{out}");
    for want in [
        "aim-touchscreen\n      Classes: TOUCH | TOUCH_MT\n      Path: /dev/input/event0",
        // keyboard.builtIn, from its .idc; the image's key layout.
        "aim-keyboard (aka device 0 - built-in keyboard)\n      Classes: KEYBOARD | ALPHAKEY",
        "KeyLayoutFile: /system/usr/keylayout/Generic.kl",
        // A pointer device (touch.deviceType = pointer): its events are a
        // mouse's.
        "aim-mouse\n      Classes: TOUCH\n      Path: /dev/input/event2",
        // The sysfs root EventHub finds through /sys/dev/char.
        "SysfsDevicePath: /sys/devices/virtual\n",
        "key: device 0 code 48 value 1",
    ] {
        assert!(out.contains(want), "missing {want:?}");
    }
}

/// uevent sockets, the evdev nodes' `uevent` attributes, and sysfs device
/// trees that ignore a value init wrote for a device that does not exist.
#[test]
fn uevents() {
    use aim_host_display::input::{device_dir, devices, server::Devices};
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_uevent");
    let usb = g.runtime.join("kernfs/sys/class/android_usb/android0");
    std::fs::create_dir_all(&usb).unwrap();
    aim_storage::kernfs::create(&usb.join("enable"), 0o644, "0").unwrap();
    let prog = g.build(&clang, "t_uevent");
    let socket = g.runtime.join("display.sock");
    let _devs = Devices::create(&device_dir(&socket), devices(1080, 1920, 254.0, 254.0)).unwrap();
    let (ok, out) = g.run(&["--display", socket.to_str().unwrap(), &prog]);
    println!("{out}");
    assert!(ok && out.contains("PASS"), "t_uevent failed:\n{out}");
    native_children(&out, 1);
}

#[test]
fn uevents_hotplug() {
    use aim_host_display::input::{device_dir, devices, server::Devices};
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_uevent_hotplug");
    let prog = g.build(&clang, "t_uevent");
    let socket = g.runtime.join("display.sock");
    let dir = device_dir(&socket);
    std::fs::create_dir_all(&dir).unwrap();
    let (mut host, guest) = UnixStream::pair().unwrap();
    host.set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let controller = std::thread::spawn(move || {
        let mut live = None;
        let mut commands = Vec::new();
        let mut command = [0];
        while host.read(&mut command).unwrap() == 1 {
            commands.push(command[0]);
            match command[0] {
                b'a' => {
                    live = Some(Devices::create(&dir, devices(1080, 1920, 254.0, 254.0)).unwrap())
                }
                b'r' => drop(live.take().unwrap()),
                b'q' => {
                    // The lifetime must not be lost if a directory watcher
                    // would see the same empty directory before and after.
                    drop(Devices::create(&dir, devices(1080, 1920, 254.0, 254.0)).unwrap());
                }
                _ => panic!("unexpected hotplug command"),
            }
            host.write_all(&command).unwrap();
        }
        commands
    });
    let (ok, out) = g.run_with(
        &["--display", socket.to_str().unwrap(), &prog, "hotplug"],
        vec![guest.into()],
    );
    assert_eq!(controller.join().unwrap(), b"arq");
    native_children(&out, 1);
    println!("{out}");
    assert!(
        ok && out.contains("PASS"),
        "t_uevent hotplug failed:\n{out}"
    );
}
