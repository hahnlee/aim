use super::*;

fn sh(script: &str) -> Command {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", script]);
    command
}

/// A stopped bench stops guest-init (on SIGTERM, as it stops its
/// services) and then aim-display, and reaps both (#301).
#[test]
fn stopping_a_run_stops_both_children() {
    let marker = std::env::temp_dir().join(format!("bench-stop-{}", std::process::id()));
    let _ = fs::remove_file(&marker);
    let script = format!(
        "trap 'touch {}; exit 0' TERM; while :; do sleep 0.1; done",
        marker.display()
    );
    let init = sh(&script).spawn().unwrap();
    let display = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    // Let the trap be set before the signal.
    std::thread::sleep(Duration::from_millis(300));
    stop::stop(stop::Running {
        display: Some(display.id()),
        init: Some(init.id()),
        ..Default::default()
    });
    assert!(marker.exists(), "guest-init got no SIGTERM");
    for pid in [init.id(), display.id()] {
        // SAFETY: probing a pid this test started and stop reaped.
        assert_eq!(
            unsafe { libc::kill(pid as i32, 0) },
            -1,
            "pid {pid} still there"
        );
    }
    let _ = fs::remove_file(&marker);
}

#[test]
fn actual_child_status_and_stderr_are_preserved() {
    assert_eq!(
        run_guest_command(
            &mut sh("printf '1\\n'; printf 'note' >&2"),
            Duration::from_secs(2)
        )
        .unwrap(),
        "1\n"
    );
    let error = run_guest_command(
        &mut sh("printf 'partial'; printf 'query failed' >&2; exit 1"),
        Duration::from_secs(2),
    )
    .unwrap_err();
    assert!(error.contains("exit status: 1"), "{error}");
    assert!(
        error.contains("stdout: partial; stderr: query failed"),
        "{error}"
    );
    assert!(
        error.contains("/bin/sh") && error.contains("pid "),
        "{error}"
    );
    let error = run_guest_command(
        &mut sh("printf 'before signal' >&2; kill -TERM $$"),
        Duration::from_secs(2),
    )
    .unwrap_err();
    assert!(
        error.contains("signal: 15") && error.contains("before signal"),
        "{error}"
    );
    let error = run_guest_command(
        &mut sh("printf 'before kill' >&2; kill -KILL $$"),
        Duration::from_secs(2),
    )
    .unwrap_err();
    assert!(
        error.contains("SIGKILL")
            && error.contains("signal: 9")
            && error.contains("before kill"),
        "{error}"
    );
    let error = run_guest_command(
        &mut sh("printf '%s' $$; exec sleep 10"),
        Duration::from_millis(50),
    )
    .unwrap_err();
    assert!(
        error.contains("timed out after 50ms") && error.contains("signal: 15"),
        "{error}"
    );
    let pid: i32 = error
        .split("stdout: ")
        .nth(1)
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        -1,
        "child {pid} must be reaped"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}
#[test]
fn inherited_writer_does_not_extend_capture_deadline() {
    let start = Instant::now();
    let error = run_guest_command(&mut sh(
        "sleep 10 & child=$!; printf 'birth='; ps -p $child -o lstart=; printf 'child=%s\\n' $child; exit 0"),
        Duration::from_millis(150)).unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(2), "{error}");
    assert!(
        error.contains("status exit status: 0")
            && error.contains("output pipes eof=false/false"),
        "{error}"
    );
    let pid: i32 = error
        .split("child=")
        .last()
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let birth = error
        .split("stdout: birth=")
        .nth(1)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .trim();
    // The fixture started this descendant. Check the retained birth evidence
    // before terminating this individual PID; never signal a process group.
    let actual = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&actual.stdout).trim(), birth);
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let deadline = Instant::now() + Duration::from_secs(2);
    while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}
