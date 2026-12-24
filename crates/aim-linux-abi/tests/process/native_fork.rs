//! Native fork: latency and what a child inherits.

use super::*;

/// fork+exit+wait and fork+exec+exit+wait latency (printed, not asserted).
#[test]
fn process_latency() {
    let Some(root) = root() else { return };
    let out = linux_run(root, &[PROGRAM, "bench"], |_| {});
    eprintln!("{}", String::from_utf8_lossy(&out.stdout));
    assert!(out.status.success());
}

/// fork+exit+wait of a process with zygote's shape: thousands of mappings
/// and hundreds of MiB of touched memory (printed, not asserted).
#[test]
fn fork_latency_with_a_large_address_space() {
    let Some(root) = root() else { return };
    let out = linux_run(root, &[PROGRAM, "bench_mappings", "4000", "300"], |_| {});
    eprintln!("{}", String::from_utf8_lossy(&out.stdout));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn native_fork_debugger() {
    let Some(root) = root() else { return };
    let program = "/data/local/tmp/t_ptrace";
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ndk/t_ptrace.c");
    let status = Command::new(ndk_clang().unwrap())
        .args(["-O1", "-D_GNU_SOURCE", "-Wall", "-Werror", "-o"])
        .arg(root.join(program.trim_start_matches('/')))
        .arg(src)
        .status()
        .unwrap();
    assert!(status.success());
    for (args, events, forks) in [
        (&[program, "--fork-events"][..], 1, 6),
        (&[program, "--trace-clone-events", "16"][..], 16, 32),
    ] {
        let out = linux_run(root, args, |_| {});
        let log = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success()
                && stdout.contains("PASS")
                && (events != 1 || stdout.contains("ok own_files_thread"))
                && stdout.matches("ok trace_clone_events").count() == events
                && log.matches("[native-fork] ready pid=").count() == forks
                && !log.contains("[native-fork] spawn"),
            "{stdout}\n{log}"
        );
    }
}

#[test]
fn native_fork_waiters() {
    let Some(root) = root() else { return };
    let out = linux_run(root, &[PROGRAM, "fork_waiters"], |_| {});
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("ok fork_waiters")
            && log.matches("[native-fork] ready pid=").count() == 10
            && !log.contains("[native-fork] fallback")
            && !log.contains("[native-fork] spawn"),
        "{log}"
    );
}

/// `--spawn-forks` applies to the program's own forks, not its children's.
#[test]
fn spawn_forks_are_fresh_processes() {
    let Some(root) = root() else { return };
    let out = linux_run(root, &["--spawn-forks", PROGRAM, "fork_memory"], |_| {});
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("ok fork_memory")
            && log.contains("reason=spawn-forks")
            && !log.contains("[native-fork] ready"),
        "{log}"
    );
}

#[test]
fn native_fork_binder_pty() {
    use std::os::unix::net::UnixListener;
    let Some(root) = root() else { return };
    let namespace = NativeNamespace::new("fork-binder");
    let dir = &namespace.directory.canonicalize().unwrap();
    let locator = dir.join("posix-control-owner");
    let name = format!("dev.aim.test.fork.{}", std::process::id());
    let _server = aim_binder_host::server::Server::start(&name).unwrap();
    let table = dir.join("by-pid");
    let pty = aim_storage::pty_owner::transport::RunningServer::start_with_credentials(
        &format!("{name}.pty"),
        dir,
        &table,
    )
    .unwrap();
    pty.config.write(&dir.join("pty-control-owner")).unwrap();
    let map = dir.join("path-map");
    std::fs::create_dir(dir.join("dev")).unwrap();
    std::fs::write(
        &map,
        format!(
            "root\t/\t{}\nrw\t/dev\t{}/dev\n",
            root.display(),
            dir.display()
        ),
    )
    .unwrap();
    // Exercise the daemon launch profile without loading a graphics library.
    let _socket = UnixListener::bind(dir.join("gpu.sock")).unwrap();
    std::os::unix::fs::symlink("libEGL.dylib", dir.join("libGLESv2.dylib")).unwrap();
    std::fs::File::create(dir.join("libEGL.dylib")).unwrap();
    aim_storage::mount_namespace::Namespace::open(dir, "fork-binder")
        .unwrap()
        .initialize(&std::fs::read_to_string(&map).unwrap())
        .unwrap();
    std::fs::write(table.join("clock-change"), []).unwrap();
    let path = dir.join("input");
    std::fs::write(&path, b"ab").unwrap();
    for (case, forks) in [("fork_binder_pty", 3), ("fork_watchers", 2)] {
        let input = std::fs::File::open(&path).unwrap();
        let out = linux_run(
            root,
            &[
                "--by-pid",
                table.to_str().unwrap(),
                "--posix-control",
                locator.to_str().unwrap(),
                "--path-map",
                map.to_str().unwrap(),
                "--binder",
                &name,
                "--gpu",
                dir.to_str().unwrap(),
                PROGRAM,
                case,
            ],
            |cmd| {
                cmd.stdin(input);
            },
        );
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains(&format!("ok {case}"))
                && log.matches("[native-fork] ready pid=").count() == forks
                && !log.contains("[native-fork] fallback"),
            "{case}: {log}"
        );
    }
    drop(pty);
}

#[test]
fn native_fork_default() {
    let Some(root) = root() else { return };
    for (case, forks) in [
        ("fork_memory", 1),
        ("fork_during_mapping", 2),
        ("fork_group_exit", 2),
        ("fork_join", 4),
        ("clone_replace", 2),
        ("clone_file_slots", 1),
        ("clone_poll_files", 1),
        ("clone_files", 7),
        ("clone_edges", 1),
        ("fork_edges", 1),
        ("untraced_edges", 1),
        ("fasync_fork_once", 2),
        ("inotify_late_async", 1),
        ("fork_epoll_control", 1),
        ("fork_epoll_remote", 1),
        ("fork_epoll_peer_exit", 1),
        ("fork_epoll_last_alias", 1),
        ("epoll_fork", 1),
        ("clone_watches", 2),
        ("clone_process_options", 1),
        ("clone_new_mount_namespace", 1),
        ("fork_timer", 2),
        ("fork_signal_state", 1),
        ("fork_posix_timer", 4),
        ("fork_socket_poll", 2),
        ("fork_queue_poll", 2),
        ("fork_child_wait", 4),
        ("fork_pidfd_poll", 2),
        ("fork_masked_poll", 2),
        ("fork_pipe_poll", 2),
        ("fork_inotify_read", 2),
        ("fork_inotify_select", 2),
        ("fork_service_waits", 2),
        ("own_files_thread", 1),
    ] {
        let out = linux_run(root, &[PROGRAM, case], |_| {});
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains(&format!("ok {case}"))
                && log.matches("[native-fork] ready pid=").count() == forks
                && !log.contains("[native-fork] fallback")
                && !log.contains("pidfd reap watch close:")
                && !log.contains("[native-fork] failed"),
            "{case}: {log}"
        );
    }

    for case in [
        "fork_wait",
        "fork_proc_pool",
        "fork_contention",
        "vfork_wait",
        "exec_image",
        "pipe_echo",
        "fork_new_code",
        "epoll_fork",
        "kqueue_fd_cloexec_fork",
        "fork_memory_runs",
        "fork_untouched_runs",
        "identity",
        "oom_score_adj",
        "mount_ns",
        "pidfd_poll",
        "pidfd_dup",
        "waitid_variants",
        "default_sigchld_sigtimedwait",
    ] {
        let out = linux_run(root, &[PROGRAM, case], |_| {});
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains(&format!("ok {case}\n"))
                && log.contains("[native-fork] ready pid="),
            "{case}: {log}"
        );
    }
    let out = linux_run(root, &[PROGRAM, "bench_mappings", "4000", "300"], |_| {});
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && log.matches("[native-fork] ready pid=").count() == 20,
        "{log}"
    );
    eprintln!("{}", String::from_utf8_lossy(&out.stdout));
}
