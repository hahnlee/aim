//! Isolated logdw and logdr tests using private sockets.
//! LXCR identifies a transport frame, not an authenticated host principal.
use super::*;
use std::os::unix::net::UnixDatagram;

const COUNT: usize = 512;
const SLOT: usize = 4096;
const FRAME: usize = 16;

fn cpu_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: ts is writable.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) },
        0
    );
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

// The guest fixture produces the same slot layout with recvmsg + SCM_CREDENTIALS.
// Read directly into the slot, replacing the transport prefix with the record
// metadata. One byte beyond the largest legal packet detects truncation.
fn receive(socket: &UnixDatagram, slot: &mut [u8]) -> std::io::Result<usize> {
    let n = socket.recv(slot)?;
    assert!((FRAME + 11..SLOT).contains(&n));
    assert_eq!(&slot[..4], b"LXCR");
    slot.copy_within(4..FRAME, 0);
    slot[12..FRAME].copy_from_slice(&((n - FRAME) as u32).to_le_bytes());
    Ok(n)
}

fn bind(g: &Guest) -> UnixDatagram {
    let path = g.runtime.join("dev/socket/logdw");
    let socket = UnixDatagram::from(bind_in(path.parent().unwrap(), "logdw", libc::SOCK_DGRAM));
    let size: i32 = 212_992;
    // SAFETY: the option reads a live int on our socket.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&raw const size).cast(),
            size_of_val(&size) as _,
        )
    };
    assert_eq!(rc, 0);
    socket
}

// Keep the last 512 records while a separate Android process writes to
// /dev/socket/logdw. Only the sequenced workload counts towards delivery.
fn burst(g: &Guest, prog: &str) {
    let socket = bind(g);
    socket
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let mut ring = vec![0u8; SLOT * COUNT];
    let mut received = 0;
    let mut total = 0;
    let mut last = None;
    let mut history = std::collections::VecDeque::with_capacity(COUNT);
    std::thread::scope(|scope| {
        let sender = scope.spawn(|| g.run(&[prog, "burst"]));
        loop {
            let finished = sender.is_finished();
            let start = total % COUNT * SLOT;
            let slot = &mut ring[start..start + SLOT];
            let n = match receive(&socket, slot) {
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if finished {
                        break;
                    }
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            total += 1;
            let seq = sequence(&slot[..n]);
            if history.len() == COUNT {
                history.pop_front();
            }
            history.push_back(seq);
            if let Some(seq) = seq {
                assert!(seq < 30000 && last.is_none_or(|prev| prev < seq));
                last = Some(seq);
                received += 1;
            }
        }
        let (ok, out) = sender.join().unwrap();
        assert!(ok, "{out}");
    });
    std::fs::remove_file(g.runtime.join("dev/socket/logdw")).unwrap();
    assert!(received > COUNT);
    for (index, expected) in history.into_iter().enumerate() {
        let start = (total + index) % COUNT * SLOT;
        let slot = &ring[start..start + SLOT];
        let len = u32::from_le_bytes(slot[12..FRAME].try_into().unwrap()) as usize;
        assert_eq!(sequence(&slot[..FRAME + len]), expected);
    }
    println!("burst {received}/30000");
}

fn sequence(slot: &[u8]) -> Option<usize> {
    let text = slot[FRAME + 11..].strip_prefix(b"\x06AIM\0")?;
    assert_eq!(text.len(), 112);
    assert_eq!(text[111], 0);
    Some(std::str::from_utf8(&text[..111]).unwrap().parse().unwrap())
}

fn batch(g: &Guest, prog: &str, native: bool) -> f64 {
    let socket = bind(g);
    let mode = if native { "native" } else { "guest" };
    let (ok, out) = g.run_with(&[prog, mode], vec![socket.try_clone().unwrap().into()]);
    std::fs::remove_file(g.runtime.join("dev/socket/logdw")).unwrap();
    assert!(ok, "{out}");
    let meta: Vec<u64> = out
        .lines()
        .find_map(|s| s.strip_prefix("batch "))
        .expect(&out)
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
    socket.set_nonblocking(true).unwrap();
    let (records, elapsed) = if native {
        let mut records = vec![1u8; SLOT * COUNT];
        let start = cpu_ns();
        for slot in records.chunks_exact_mut(SLOT) {
            receive(&socket, slot).unwrap();
        }
        (records, cpu_ns() - start)
    } else {
        let records = std::fs::read(g.runtime.join("data/local/tmp/records")).unwrap();
        (records, meta[3])
    };
    assert_eq!(
        socket.recv(&mut [0]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(records.len(), COUNT * SLOT);
    for (i, slot) in records.chunks_exact(SLOT).enumerate() {
        for (word, value) in slot[..12].chunks_exact(4).zip(&meta[..3]) {
            assert_eq!(word, (*value as u32).to_le_bytes());
        }
        let len = u32::from_le_bytes(slot[12..16].try_into().unwrap()) as usize;
        let data = &slot[FRAME..FRAME + len];
        // Pinned liblog's packed android_log_header_t, then a MAIN text log.
        assert_eq!(data[0], 0);
        assert_eq!(data[1..3], (meta[0] as u16).to_le_bytes());
        assert!(u32::from_le_bytes(data[7..11].try_into().unwrap()) < 1_000_000_000);
        assert_eq!(&data[11..], format!("\x06AIM\0{i:0111}\0").as_bytes());
    }
    elapsed as f64 / COUNT as f64
}

#[test]
#[ignore = "native logdw CPU comparison; run in release mode with --ignored --nocapture"]
fn native_log_ingress() {
    let clang = ndk_clang().expect("pinned NDK");
    let g = Guest::new(&image().expect("original image"), "log-ingress");
    let prog = g.build(&clang, "t_log_ingress");
    std::fs::write(
        g.runtime.join("sockets"),
        "logd\t/dev/socket/logdw\tdgram\tdgram\tpasscred\t-\n",
    )
    .unwrap();
    for native in [false, true] {
        batch(&g, &prog, native);
    }
    for native in [false, true, true, false].repeat(5) {
        println!(
            "{} {:.1} ns/record",
            if native { "native" } else { "guest" },
            batch(&g, &prog, native)
        );
    }
    for _ in 0..3 {
        burst(&g, &prog);
    }
}

#[test]
fn native_log_daemon_round_trip() {
    use aim_android_init::ImageRoot;
    use aim_android_init::props::load::{
        PropertyInitOptions, create_serialized_property_info, property_init,
    };
    use std::io::{BufRead, BufReader};
    let Some(image) = image() else {
        aim_paths::skip("the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "log-daemon");
    let root = ImageRoot::new(&image);
    let vendor_api_level = aim_android_init::rc::vendor_android_version(&root).unwrap_or(36);
    let info = create_serialized_property_info(&root, vendor_api_level, &mut Vec::new()).unwrap();
    let mut props =
        aim_guest_init::props::mapped_properties(&g.runtime.join("dev/__properties__"), info)
            .unwrap();
    property_init(
        &mut props,
        &root,
        &PropertyInitOptions {
            vendor_api_level,
            ..Default::default()
        },
    );
    let dir = g.runtime.join("dev/socket");
    std::fs::remove_dir(&dir).unwrap();
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_aim-logd"))
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(daemon.stdout.take().unwrap());
    let mut ready = String::new();
    output.read_line(&mut ready).unwrap();
    assert_eq!(ready.trim(), "ready");
    let ready = props.init_set("logd.ready", "true");
    assert_eq!(ready.error, None);
    for message in ["first-record", "second-record"] {
        let (ok, out) = g.run(&["/system/bin/log", "-t", "IngressTest", message]);
        assert!(ok, "{out}");
    }
    let (ok, out) = g.run(&[
        "/system/bin/logcat",
        "-d",
        "-b",
        "main",
        "-v",
        "raw",
        "-s",
        "IngressTest",
    ]);
    let (queried, size) = g.run(&["/system/bin/logcat", "-b", "main", "-g"]);
    let (reloaded, reload_output) = g.run(&["/system/bin/logd", "--reinit"]);
    let (cleared, denied) = g.run(&["/system/bin/logcat", "-b", "main", "-c"]);
    let (read, retained) = g.run(&[
        "/system/bin/logcat",
        "-b",
        "main",
        "-d",
        "-v",
        "raw",
        "-t",
        "1.000000000",
        "-s",
        "IngressTest",
    ]);
    drop(daemon.stdin.take());
    let status = daemon.wait().unwrap();
    let mut stats = String::new();
    output.read_to_string(&mut stats).unwrap();
    assert!(status.success() && stats.contains("rejected=0 "), "{stats}");
    assert!(ok && out.contains("first-record\nsecond-record\n"), "{out}");
    assert!(
        queried && size.contains("main: ring buffer is 256 KiB"),
        "{size}"
    );
    // Standalone mode has no guest identity table, even for a claimed UID 0.
    assert!(!reloaded, "{reload_output}");
    assert!(!cleared, "{denied}");
    assert!(
        read && retained.contains("first-record\nsecond-record\n"),
        "{retained}"
    );
    assert!(
        !dir.join("logd").exists() && !dir.join("logdr").exists() && !dir.join("logdw").exists()
    );
}
