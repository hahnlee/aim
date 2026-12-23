use super::*;

fn strings(args: &[OsString]) -> Vec<&str> {
    args.iter().map(|a| a.to_str().unwrap()).collect()
}

#[test]
fn the_display_server_is_up_at_its_socket_and_down_once_it_ends() {
    let root = std::env::temp_dir().join(format!("aimctl-display-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let files = Files::of(&root.join("data")).unwrap();
    fs::create_dir_all(files.dir()).unwrap();
    let later = Instant::now() + Duration::from_secs(10);
    let mut running = Command::new("/bin/sleep").arg("10").spawn().unwrap();
    assert_eq!(display_state(&files, &mut running, later).unwrap(), None);
    // A deadline passed is a display server that did not come up.
    let past = Instant::now() - Duration::from_millis(1);
    assert_eq!(
        display_state(&files, &mut running, past).unwrap(),
        Some(false)
    );
    fs::write(files.display(), b"").unwrap();
    assert_eq!(
        display_state(&files, &mut running, past).unwrap(),
        Some(true)
    );
    fs::remove_file(files.display()).unwrap();
    running.kill().unwrap();
    running.wait().unwrap();
    assert_eq!(
        display_state(&files, &mut running, later).unwrap(),
        Some(false)
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn headless_display_receives_stream_and_refresh_options() {
    let files = Files::of(Path::new("/d")).unwrap();
    let args = display_args(
        &files,
        DisplayOptions {
            mode: DisplayMode::Headless(120),
            video_stream: true,
        },
    );
    assert!(args.iter().any(|arg| arg == "--video-stream"));
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--refresh-rate", "120"])
    );
}

#[test]
fn a_data_directory_too_long_for_its_socket_is_refused() {
    let data = Path::new("/").join("d".repeat(100));
    let files = Files::of(&data).unwrap();
    let error = inputs(&files, &crate::inputs::Inputs::default()).unwrap_err();
    assert!(error.contains("too long for a Unix socket"), "{error}");
}

#[test]
fn the_display_server_lives_in_the_state_directory() {
    let files = Files::of(Path::new("/d")).unwrap();
    assert_eq!(
        strings(&display_args(&files, DisplayOptions::default())),
        [
            "--socket",
            "/d.aimctl/display",
            "--size",
            "1080x1920",
            "--capture",
            "/d.aimctl/capture.bmp"
        ]
    );
    assert!(
        strings(&display_args(
            &files,
            DisplayOptions {
                video_stream: true,
                ..Default::default()
            }
        ))
        .contains(&"--video-stream")
    );
    assert_eq!(
        strings(&display_args(
            &files,
            DisplayOptions {
                mode: DisplayMode::Windows,
                ..Default::default()
            }
        )),
        [
            "--socket",
            "/d.aimctl/display",
            "--mode",
            "windows",
            "--apps",
            "/d.aimctl/apps",
            "--capture",
            "/d.aimctl/capture.bmp"
        ]
    );
}

#[test]
fn resident_starts_the_selected_headless_clock() {
    let files = Files::of(Path::new("/d")).unwrap();
    for hz in [60, 90, 120] {
        let args = display_args(
            &files,
            DisplayOptions {
                mode: DisplayMode::Headless(hz),
                ..Default::default()
            },
        );
        assert_eq!(
            strings(&args),
            [
                "--socket",
                "/d.aimctl/display",
                "--mode",
                "headless",
                "--refresh-rate",
                &hz.to_string(),
                "--capture",
                "/d.aimctl/capture.bmp"
            ]
        );
    }
}

#[test]
fn guest_init_boots_the_data_directory() {
    let files = Files::of(Path::new("/d")).unwrap();
    let args = guest_init_args(&files, &crate::inputs::Inputs::default()).unwrap();
    let args = strings(&args);
    let after = |flag: &str| args[args.iter().position(|a| *a == flag).unwrap() + 1];
    assert_eq!(after("--data"), "/d");
    assert_eq!(after("--display"), "/d.aimctl/display");
    assert_eq!(Path::new(after("--gpu-daemon")), aim_paths::gpu_daemon());
    assert!(!args.contains(&"--gpu"));
    assert!(args.contains(&"--run"));
    assert!(!args.contains(&"--binder-trace"));
    assert!(!args.contains(&"--androidboot"));
    let shims = shims_args(&files, false, &crate::inputs::Inputs::default());
    let shims = strings(&shims);
    assert_eq!(
        shims[shims.iter().position(|a| *a == "--data").unwrap() + 1],
        "/d/data"
    );
    assert_eq!(
        shims[shims.iter().position(|a| *a == "--into").unwrap() + 1],
        "/d.aimctl/apps"
    );
    assert!(shims.contains(&"--scoped"));
    // The user's own guest keeps the stable identifiers.
    assert!(
        !strings(&shims_args(&files, true, &crate::inputs::Inputs::default()))
            .contains(&"--scoped")
    );
    assert!(files.is_of(Path::new("/d")) && !files.is_of(Path::new("/e")));
}

#[test]
fn selected_inputs_reach_init_display_and_shims() {
    let files = Files::of(Path::new("/d")).unwrap();
    let selected = crate::inputs::Inputs {
        image: "/image".into(),
        host_runtime: "/runtime".into(),
        userdata: "/templates".into(),
        binder_trace: Some("/trace.tsv".into()),
        private_logd: None,
        adb_port: Some(5637),
        locale: Some("en-US".into()),
    };
    let args = guest_init_args(&files, &selected).unwrap();
    let args = strings(&args);
    let after = |flag: &str| args[args.iter().position(|arg| *arg == flag).unwrap() + 1];
    assert_eq!(after("--image"), "/image");
    assert_eq!(after("--linux-run"), "/runtime/linux-run");
    assert_eq!(after("--image-logd"), "/runtime/aim-logd");
    assert_eq!(after("--userdata"), "/templates");
    assert_eq!(after("--binder-trace"), "/trace.tsv");
    assert_eq!(after("--androidboot"), "aim.adb.port=5637");
    let shims = shims_args(&files, false, &selected);
    let shims = strings(&shims);
    assert!(shims.windows(2).any(|pair| pair == ["--image", "/image"]));
    assert!(
        shims
            .windows(2)
            .any(|pair| pair == ["--host", "/runtime/aim-display"])
    );
}

/// `program` with `args`, in a session of its own, SIGTERM ignored
/// when `deaf`.
fn spawn(program: &str, args: &[&str], deaf: bool) -> Child {
    let mut command = Command::new(program);
    command.args(args);
    // SAFETY: setsid and signal are async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            libc::setsid();
            if deaf {
                libc::signal(libc::SIGTERM, libc::SIG_IGN);
            }
            Ok(())
        })
    };
    command.spawn().unwrap()
}

#[test]
fn children_deaf_to_sigterm_are_killed() {
    let mut children = vec![
        spawn("/bin/sleep", &["600"], false),
        spawn("/bin/sleep", &["600"], true),
    ];
    let deaf = children[1].id();
    let start = Instant::now();
    assert_eq!(end(&mut children, Duration::from_millis(300)), [deaf]);
    assert!(start.elapsed() < Duration::from_secs(5));
    for child in &mut children {
        assert!(child.try_wait().unwrap().is_some());
    }
}

/// A stand-in for `aimctl run`: a session leader that holds `lock`,
/// with a child of its own (the display server), both SIGTERM-deaf
/// when `deaf`. It is reaped by a thread, as launchd reaps a run.
fn fake_run(lock: &Path, deaf: bool) -> u32 {
    let script = "fork or exec '/bin/sleep', '600'; \
                  use Fcntl ':flock'; open my $f, '>', $ARGV[0] or die; \
                  flock $f, LOCK_EX or die; sleep 600";
    let mut run = spawn(
        "/usr/bin/perl",
        &["-e", script, lock.to_str().unwrap()],
        deaf,
    );
    let pid = run.id();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !state::held(lock) {
        assert!(
            Instant::now() < deadline,
            "the fake run never took its lock"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::spawn(move || run.wait());
    pid
}

#[test]
fn stop_kills_a_run_deaf_to_sigterm_with_its_children() {
    let lock = std::env::temp_dir().join(format!("aimctl-stop-{}", std::process::id()));
    let pid = fake_run(&lock, true);
    let mut workers = vec![ProcessIdentity::running(pid as i32).unwrap()];
    collect_descendants(&mut workers, Instant::now() + Duration::from_secs(2)).unwrap();
    assert!(workers.len() > 1);
    assert_eq!(end_run(&lock, pid, Duration::from_millis(300)), Ok(true));
    assert!(!state::held(&lock));
    assert!(all_ended(&workers).unwrap());
    // A run that exits on SIGTERM may orphan its child; retained birth
    // evidence still permits individual-PID cleanup after reparenting.
    let pid = fake_run(&lock, false);
    let mut workers = vec![ProcessIdentity::running(pid as i32).unwrap()];
    collect_descendants(&mut workers, Instant::now() + Duration::from_secs(2)).unwrap();
    assert!(workers.len() > 1);
    assert_eq!(end_run(&lock, pid, KILL_PATIENCE), Ok(false));
    assert!(all_ended(&workers).unwrap());
    fs::remove_file(&lock).unwrap();
}

#[test]
fn patience_that_ends_before_a_snapshot_still_kills() {
    let lock = std::env::temp_dir().join(format!("aimctl-no-patience-{}", std::process::id()));
    let pid = fake_run(&lock, true);
    let mut workers = vec![ProcessIdentity::running(pid as i32).unwrap()];
    collect_descendants(&mut workers, Instant::now() + Duration::from_secs(2)).unwrap();
    assert_eq!(end_run(&lock, pid, Duration::ZERO), Ok(true));
    assert!(all_ended(&workers).unwrap());
    fs::remove_file(&lock).unwrap();
}

#[test]
fn stop_leaves_a_foreign_member_of_the_same_group_alive() {
    let lock = std::env::temp_dir().join(format!("aimctl-foreign-{}", std::process::id()));
    let mut command = Command::new("/usr/bin/perl");
    command.args(["-e", "use Fcntl ':flock'; open my $f, '>', $ARGV[0] or die; flock $f, LOCK_EX or die; sleep 600"])
        .arg(&lock);
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut run = command.spawn().unwrap();
    let owner = ProcessIdentity::running(run.id() as i32).unwrap();
    let mut peer_command = Command::new("/bin/sleep");
    peer_command.arg("600");
    unsafe {
        peer_command.pre_exec(move || {
            if libc::setpgid(0, owner.host_pid) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut peer = peer_command.spawn().unwrap();
    let peer_birth = ProcessIdentity::running(peer.id() as i32).unwrap();
    let reaper = std::thread::spawn(move || run.wait());
    let result = end_run_owned(&lock, owner, Duration::from_millis(300));
    let peer_live = same_birth(peer_birth);
    signal_owned(owner, libc::SIGKILL).unwrap();
    reaper.join().unwrap().unwrap();
    peer.kill().unwrap();
    peer.wait().unwrap();
    let _ = fs::remove_file(&lock);
    assert_eq!(result, Ok(true));
    assert_eq!(peer_live, Ok(true));
}

#[test]
fn registered_worker_can_exit_naturally_but_is_never_signalled() {
    let root =
        std::env::temp_dir().join(format!("aimctl-worker-{}-{}", std::process::id(), now()));
    fs::create_dir(&root).unwrap();
    let files = Files::of(&root.join("data")).unwrap();
    fs::create_dir_all(files.by_pid()).unwrap();
    let mut child = Command::new("/bin/cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let birth = ProcessIdentity::running(child.id() as i32).unwrap();
    aim_storage::process_namespace::register_mount_namespace(&files.by_pid(), birth, "test")
        .unwrap();
    let err =
        verify_registered_workers_ended(&files, Instant::now() + Duration::from_millis(25))
            .unwrap_err();
    assert!(err.contains("registered worker still live"));
    assert!(child.try_wait().unwrap().is_none());
    let reaper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        drop(child.stdin.take());
        child.wait().unwrap()
    });
    let result =
        verify_registered_workers_ended(&files, Instant::now() + Duration::from_secs(3));
    assert!(reaper.join().unwrap().success());
    result.unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn stale_birth_never_signals_the_current_process() {
    let mut child = spawn("/bin/sleep", &["600"], false);
    let actual = ProcessIdentity::running(child.id() as i32).unwrap();
    let mut stale = actual;
    stale.start_seconds += 1;
    let result = signal_owned(stale, libc::SIGKILL);
    let still_live = same_birth(actual);
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(result, Ok(()));
    assert_eq!(still_live, Ok(true));
}

#[test]
fn tail_of_a_log() {
    let path = std::env::temp_dir().join(format!("aimctl-tail-{}", std::process::id()));
    fs::write(&path, "0123456789").unwrap();
    assert_eq!(tail(&path, 4), "6789");
    assert_eq!(tail(&path, 40), "0123456789");
    fs::remove_file(&path).unwrap();
    assert_eq!(tail(&path, 4), "");
}
