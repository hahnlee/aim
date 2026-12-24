//! Process lifecycle on the syscall layer: fork, vfork, execve (ELF, `#!`
//! scripts, argv[0] and AT_EXECFN), wait4/waitid, pidfds, identity and
//! death by signal, checked by an NDK-built guest program
//! (`tests/guest/process.c`) and the image's own mksh.
//!
//! The guest root is a small copy of the pinned full image (linker64, the
//! runtime APEX and mksh) plus the test program. Skipped when the image or
//! the NDK is not installed.

use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[path = "process/identity.rs"]
mod identity;
#[path = "process/native_fork.rs"]
mod native_fork;

const PROGRAM: &str = "/data/local/tmp/process";

fn ndk_clang() -> Option<PathBuf> {
    aim_paths::ndk_clang(35)
}

/// Copy a guest path of the image into `dst`, keeping symlinks (absolute in
/// the image's namespace) and following them.
fn mirror(dst: &Path, guest: &str) {
    let rel = guest.trim_start_matches('/');
    let (from, to) = (aim_paths::original_image().join(rel), dst.join(rel));
    if to.symlink_metadata().is_ok() {
        return;
    }
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    let meta = from.symlink_metadata().unwrap();
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(&from).unwrap();
        std::os::unix::fs::symlink(&target, &to).unwrap();
        let t = target.to_string_lossy().into_owned();
        let next = if t.starts_with('/') {
            t
        } else {
            format!("{}/{t}", Path::new(guest).parent().unwrap().display())
        };
        mirror(dst, &next);
    } else if meta.is_dir() {
        for e in std::fs::read_dir(&from).unwrap().flatten() {
            mirror(dst, &format!("{guest}/{}", e.file_name().to_string_lossy()));
        }
    } else {
        std::fs::copy(&from, &to).unwrap();
    }
}

/// The guest root, built once per test run.
fn root() -> Option<&'static Path> {
    static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();
    ROOT.get_or_init(|| {
        let Some(clang) = ndk_clang() else {
            aim_paths::skip("the pinned NDK is not installed");
            return None;
        };
        aim_paths::input(aim_paths::original_image().join("system/bin/sh"), "image")?;
        // One copy, replaced by each run.
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("process-root");
        let _ = aim_linux_abi::cache::remove_tree(&root);
        for g in [
            "/apex/com.android.runtime",
            "/system/bin/linker64",
            "/system/bin/sh",
            "/system/lib64/libc.so",
            "/system/lib64/libm.so",
            "/system/lib64/libdl.so",
        ] {
            mirror(&root, g);
        }
        std::fs::create_dir_all(root.join("data/local/tmp")).unwrap();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/guest/process.c");
        let out = Command::new(clang)
            .args(["-O1", "-Wall", "-Werror", "-o"])
            .arg(root.join(PROGRAM.trim_start_matches('/')))
            .arg(src)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Some(root)
    })
    .as_deref()
}

/// Run linux-run with `args`, killing it after a minute.
fn linux_run(root: &Path, args: &[&str], setup: impl FnOnce(&mut Command)) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_linux-run"));
    c.arg("--no-cache")
        .arg("--root")
        .arg(root)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    setup(&mut c);
    let mut child = c.spawn().unwrap();
    let (mut so, mut se) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let out = std::thread::spawn(move || {
        let mut v = Vec::new();
        so.read_to_end(&mut v).unwrap();
        v
    });
    let err = std::thread::spawn(move || {
        let mut v = Vec::new();
        se.read_to_end(&mut v).unwrap();
        v
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            break child.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Output {
        status,
        stdout: out.join().unwrap(),
        stderr: err.join().unwrap(),
    }
}

fn check(name: &str) {
    let Some(root) = root() else { return };
    let out = linux_run(root, &[PROGRAM, name], |_| {});
    let (so, se) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        out.status.success() && so.contains(&format!("ok {name}\n")),
        "{name}: {:?}\nstdout:\n{so}\nstderr:\n{se}",
        out.status
    );
}

/// `--identity` joins a native-managed table. Keep its admission evidence
/// outside the guest root, with a real controller admitting our children.
struct NativeNamespace {
    directory: PathBuf,
    controller: Option<aim_storage::posix_broker::Controller>,
}
impl NativeNamespace {
    fn new(name: &str) -> Self {
        use aim_storage::{posix_broker, posix_control::Owner, process_namespace};
        use std::os::unix::fs::DirBuilderExt;
        let directory =
            std::env::temp_dir().join(format!("aim-process-{name}-{}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let mut namespace = Self {
            directory,
            controller: None,
        };
        let process =
            process_namespace::ProcessIdentity::running(std::process::id() as i32).unwrap();
        let table = namespace.directory.join("by-pid");
        let init = process_namespace::InitRegistration::register(&table, process, name).unwrap();
        process_namespace::register_mount_namespace(&table, process, name).unwrap();
        let controller =
            posix_broker::Controller::start(format!("dev.aim.process.{name}.{}", process.host_pid))
                .unwrap();
        controller.bind_namespace(&table, &init).unwrap();
        controller
            .register_guest(Owner {
                process,
                guest_pid: 1,
            })
            .unwrap();
        controller
            .owner_config()
            .unwrap()
            .write(&namespace.directory.join("posix-control-owner"))
            .unwrap();
        namespace.controller = Some(controller);
        namespace
    }
    fn admit(&self, pid: i32) {
        let process = aim_storage::process_namespace::ProcessIdentity::running(pid).unwrap();
        self.controller
            .as_ref()
            .unwrap()
            .register_guest(aim_storage::posix_control::Owner {
                process,
                guest_pid: pid,
            })
            .unwrap();
    }
}
impl Drop for NativeNamespace {
    fn drop(&mut self) {
        if let Some(controller) = &self.controller {
            controller.shutdown().unwrap();
        }
        std::fs::remove_dir_all(&self.directory).unwrap();
    }
}

#[test]
fn fork_shares_epoll_edges_across_distinct_slots() {
    check("fork_edges");
    check("fork_epoll_control");
    check("fork_epoll_remote");
    check("fork_epoll_peer_exit");
    check("fork_epoll_last_alias");
    check("untraced_edges");
    check("exec_edges");
}

#[test]
fn clone_files_propagates_changes() {
    check("clone_replace");
    check("clone_file_slots");
    check("clone_poll_files");
    check("clone_files");
    check("clone_edges");
    check("clone_watches");
}

#[test]
fn process_clone_sets_tls_tids_and_pidfd() {
    check("clone_process_options");
}

#[test]
fn new_mount_namespace_clone_preserves_parent_view() {
    check("clone_new_mount_namespace");
}

#[test]
fn proc_snapshots_opened_after_fork_are_independent() {
    check("fork_proc_pool");
}

#[test]
fn fork_returns_twice_and_wait4_reports_the_exit() {
    check("fork_wait");
}

#[test]
fn a_forked_child_runs_code_it_makes_executable() {
    check("fork_new_code");
}

#[test]
fn mount_namespaces_bind_and_tmpfs() {
    check("mount_ns");
}

#[test]
fn xattrs_and_selinux_labels() {
    check("xattrs");
}

#[test]
fn oom_score_adj_belongs_to_the_process() {
    check("oom_score_adj");
}

#[test]
fn any_process_writes_the_random_devices() {
    check("random_writes");
}

#[test]
fn a_pf_key_socket_opens_and_closes() {
    check("pf_key");
}

#[test]
fn an_empty_scm_rights_passes_no_control_message() {
    check("empty_rights");
}

#[test]
fn a_thread_with_its_own_file_table_keeps_the_spawners_fds() {
    check("own_files_thread");
}

/// `--stdio-null`: the guest's stdio is /dev/null as init gives services,
/// while the layer's own messages (here the syscall trace) still reach the
/// original stderr, also after the guest execs.
#[test]
fn stdio_null_keeps_the_layer_log() {
    let Some(root) = root() else { return };
    let out = linux_run(
        root,
        &[
            "--stdio-null",
            "--trace",
            "/system/bin/sh",
            "-c",
            "echo visible; echo visible >&2; exec /system/bin/sh -c 'echo again'",
        ],
        |_| {},
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(out.stdout.is_empty());
    assert!(!err.contains("visible"), "{err}");
    assert!(err.contains("[linux] exit_group"), "{err}");
    assert!(err.matches("/system/bin/sh loaded").count() >= 2, "{err}");
    let load = err
        .rfind("stage=in-place.load")
        .expect("in-place exec load stage");
    let close = err
        .rfind("stage=in-place.close-on-exec")
        .expect("in-place exec close commit");
    assert!(
        load < close,
        "CLOEXEC must commit only after the new image is loaded: {err}"
    );
    assert!(
        !err.lines()
            .any(|line| line.contains("[linux] execve(") && line.contains(" = 0 ")),
        "successful in-place exec must enter the new image without returning through the dispatcher: {err}"
    );
}

#[test]
fn a_pipe_connects_parent_and_child() {
    check("pipe_echo");
}

#[test]
fn vfork_execs_an_image_binary() {
    check("vfork_wait");
    check("exec_image");
}

#[test]
fn execve_keeps_argv0_and_reports_execfn() {
    check("exec_argv");
}

#[test]
fn execve_runs_scripts_through_their_interpreter() {
    check("exec_script");
}

#[test]
fn execve_resets_handlers_and_keeps_the_mask_pending_signals_and_fds() {
    check("exec_state");
}

#[test]
fn waitid_reports_stops_continues_and_kills() {
    check("waitid_variants");
}

#[test]
fn pidfds_poll_readable_when_the_process_exits() {
    check("pidfd_poll");
}

#[test]
fn a_dup_of_a_pidfd_is_the_same_pidfd() {
    check("pidfd_dup");
}

#[test]
fn pidfd_nonblock_is_a_status_flag() {
    check("pidfd_setfl");
}

#[test]
fn host_exec_preserves_kqueue_aliases_and_pending_events() {
    check("queue_survivors");
}

#[test]
fn host_exec_closes_kqueues_without_republishing_them() {
    check("kqueue_host_exec");
}

#[test]
fn host_exec_hands_over_sockets_files_and_o_async_owners() {
    check("host_exec_fds");
}

#[test]
fn a_namespace_init_takes_siginfo_from_its_other_processes() {
    check("init_siginfo");
}

#[test]
fn a_host_exec_keeps_its_runtime_directory_beside_starting_runs() {
    std::thread::scope(|scope| {
        for _ in 0..14 {
            scope.spawn(|| (0..8).for_each(|_| check("kqueue_host_exec")));
        }
    });
}

#[test]
fn kqueue_fds_keep_their_own_cloexec_across_fork() {
    check("kqueue_fd_cloexec_fork");
}

#[test]
fn a_fork_childs_fasync_copy_signals_each_event_once() {
    check("fasync_fork_once");
    check("inotify_late_async");
}

#[test]
fn a_forked_o_async_files_record_is_shared_without_lost_changes() {
    check("fasync_shared_record");
}

#[test]
fn epoll_fds_survive_fork() {
    check("epoll_fork");
}

#[test]
fn a_forked_child_takes_signals_in_its_own_code() {
    check("fork_signal_in_code");
}

#[test]
fn fork_keeps_posix_timers_and_pending_signals_in_parent() {
    check("fork_posix_timer");
}

#[test]
fn fork_shares_timerfd_deadlines_and_expirations() {
    check("fork_timer");
}

#[test]
fn fork_copies_private_memory_and_shares_shared_memory() {
    check("fork_memory");
}

#[test]
fn fork_copies_adjacent_mappings_with_their_own_protections() {
    check("fork_memory_runs");
}

#[test]
fn fork_allocates_adjacent_untouched_mappings_with_their_own_protections() {
    check("fork_untouched_runs");
}

#[test]
fn fork_records_are_never_older_than_the_copied_memory() {
    check("fork_records_follow_memory");
}

#[test]
fn a_fork_child_reads_an_executable_memfd_closed_meanwhile() {
    check("fork_memfd_close_race");
}

#[test]
fn a_parent_that_exits_right_after_fork_leaves_a_running_child() {
    check("fork_then_exit");
}

#[test]
fn a_fatal_signal_ends_the_host_process_with_it() {
    check("death_by_signal");
}

#[test]
fn a_pending_signal_the_suspend_mask_blocks_waits() {
    check("suspend_pending");
}

#[test]
fn a_handler_without_a_restorer_returns_through_the_vdso() {
    check("vdso_sigreturn");
}

#[test]
fn seccomp_filters_are_accepted() {
    check("seccomp_filter");
}

#[test]
fn credentials_follow_linux_rules_across_fork_and_exec() {
    check("identity");
}

/// kill, pidfd_send_signal, setpriority, the scheduler calls and prlimit
/// on another process follow the kernel's uid and capability rules: an app cannot
/// reach system uid processes, a system uid with CAP_KILL and CAP_SYS_NICE
/// reaches apps.
#[test]
fn signals_and_priorities_need_permission() {
    check("permissions");
}

/// Another process's /proc owner and credentials, and the sender of its
/// SIGCHLD, as Linux reports them.
#[test]
fn another_processs_thread_and_real_time_signals() {
    check("peer_thread_signals");
}

/// A default-fatal real-time signal from another process (#2765), which
/// its parent's wait reports (#2773).
#[test]
fn a_peers_fatal_real_time_signal_kills_it() {
    check("peer_fatal_rt");
}

/// kill of an unreaped zombie succeeds, also through its gone agent.
#[test]
fn a_signal_to_an_unreaped_zombie_succeeds() {
    check("peer_zombie_signal");
}

/// tgkill of SIGSTOP or SIGKILL to a peer's thread returns 0, though
/// Darwin stops or ends the peer's agent with it.
#[test]
fn a_peers_thread_stop_and_kill_succeed() {
    check("peer_thread_stop_kill");
}

/// Signals to a stopped peer return at once and wait for its SIGCONT, but
/// SIGKILL ends it (#2980).
#[test]
fn signals_to_a_stopped_peer_wait_for_sigcont() {
    check("peer_stopped_signals");
}

/// SIGCHLD, waitid and waitpid report a child killed by a signal, one
/// Darwin cannot carry too, and an exit of 128 + a signal as an exit
/// (#2773).
#[test]
fn wait_reports_the_signal_a_child_died_of() {
    check("wait_signal_status");
}

/// A guest with a process table (`--identity`) lives in a pid namespace:
/// given the pid of a host process, every pid-taking call fails with
/// ESRCH, and the host process survives `kill`, `kill(-pgrp)` and
/// `kill(-1)`.
#[test]
fn a_guest_cannot_reach_host_processes() {
    let Some(root) = root() else { return };
    let namespace = NativeNamespace::new("pidns");
    let id = namespace.directory.join("guest");
    let locator = namespace.directory.join("posix-control-owner");
    std::fs::write(
        &id,
        "# aim-guest-init identity v1\nservice\tguest\nuid\t10050\ngid\t10050\n",
    )
    .unwrap();
    let args = [
        "--identity",
        id.to_str().unwrap(),
        "--posix-control",
        locator.to_str().unwrap(),
    ];
    host_process_unreachable(root, &args, false, Some(&namespace));
    host_process_unreachable(root, &args, true, Some(&namespace));
}

/// A guest started without a table (a test, a debugging shell) is alone in
/// a private namespace, as unable to reach host processes; its descendants
/// die with it and its table goes.
#[test]
fn a_standalone_guest_has_a_private_namespace() {
    let Some(root) = root() else { return };
    host_process_unreachable(root, &[], false, None);
    host_process_unreachable(root, &[], true, None);

    // Its init, as a namespace's: signals from inside it that it has no
    // handler for are dropped.
    let out = linux_run(root, &[PROGRAM, "ns_init_unkillable"], |_| {});
    let so = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && so.contains("ok ns_init_unkillable\n"),
        "{:?}\n{so}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );

    let out = linux_run(root, &[PROGRAM, "ns_init_exit"], |_| {});
    let so = String::from_utf8_lossy(&out.stdout);
    let pids: Vec<i32> = so
        .strip_prefix("pids ")
        .map(|l| {
            l.split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    let [init, child] = pids[..] else {
        panic!("{so}\n{}", String::from_utf8_lossy(&out.stderr))
    };
    assert!(out.status.success());
    let deadline = Instant::now() + Duration::from_secs(10);
    // SAFETY: probing a pid with signal 0.
    while unsafe { libc::kill(child, 0) } == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    // SAFETY: as above.
    assert_ne!(
        unsafe { libc::kill(child, 0) },
        0,
        "the child died with init"
    );
    let table = std::env::temp_dir().join(format!("aim-pidns-{init}"));
    assert!(!table.exists(), "{} removed", table.display());

    // A load error ends the process as the guest's exit would: the table
    // goes too.
    let failed = Command::new(env!("CARGO_BIN_EXE_linux-run"))
        .arg("--no-cache")
        .arg("--root")
        .arg(root)
        .arg("/nonexistent")
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = failed.id();
    assert_eq!(failed.wait_with_output().unwrap().status.code(), Some(127));
    let table = std::env::temp_dir().join(format!("aim-pidns-{pid}"));
    assert!(!table.exists(), "{} removed", table.display());
}

#[test]
fn sigkilled_standalone_init_leaves_no_table_or_descendants() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::ExitStatusExt;
    let Some(root) = root() else { return };
    struct Guest(std::process::Child);
    impl Drop for Guest {
        fn drop(&mut self) {
            if self.0.try_wait().unwrap().is_none() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    struct Member(aim_storage::process_namespace::ProcessIdentity);
    impl Drop for Member {
        fn drop(&mut self) {
            if self.0.is_live() {
                // SAFETY: the child started by this test, with the same incarnation.
                unsafe { libc::kill(self.0.host_pid, libc::SIGKILL) };
            }
        }
    }
    let mut init = Guest(
        Command::new(env!("CARGO_BIN_EXE_linux-run"))
            .arg("--no-cache")
            .arg("--root")
            .arg(root)
            // The watcher must survive the init process's guest exec, too.
            .args([
                "/system/bin/sh",
                "-c",
                &format!("exec {PROGRAM} ns_init_wait"),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let stdout = init.0.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        let _ = tx.send(line);
    });
    let line = rx.recv_timeout(Duration::from_secs(30)).unwrap();
    reader.join().unwrap();
    let pids = line
        .strip_prefix("pids ")
        .unwrap()
        .split_whitespace()
        .map(|pid| pid.parse::<i32>().unwrap())
        .collect::<Vec<_>>();
    let [pid, child] = pids[..] else {
        panic!("{line}")
    };
    assert_eq!(pid, init.0.id() as i32);
    let member = Member(aim_storage::process_namespace::ProcessIdentity::running(child).unwrap());
    let table = std::env::temp_dir().join(format!("aim-pidns-{pid}"));
    assert!(table.exists());
    init.0.kill().unwrap();
    assert_eq!(init.0.wait().unwrap().signal(), Some(libc::SIGKILL));
    let deadline = Instant::now() + Duration::from_secs(10);
    while (table.exists() || member.0.is_live()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !member.0.is_live(),
        "namespace member {child} died with init"
    );
    assert!(
        !table.exists(),
        "{} removed without another standalone start",
        table.display()
    );
}

/// `pid_namespace` of `tests/guest/process.c` with a host process's pid.
/// With `leader_gone`, the guest starts in a session and process group
/// whose leader has exited, as under a shell that went away.
fn host_process_unreachable(
    root: &Path,
    args: &[&str],
    leader_gone: bool,
    namespace: Option<&NativeNamespace>,
) {
    let mut host = Command::new("/bin/sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let host_pid = host.id().to_string();
    let mut argv = args.to_vec();
    argv.extend([PROGRAM, "pid_namespace", &host_pid]);
    // An orphaned guest's status is not ours to see; its output says.
    let (status, so, se) = if leader_gone {
        let (so, se) = orphaned_linux_run(root, &argv, |pid| {
            // The launcher attests the exact child before releasing it. Its
            // native parent is gone, so fork admission must not guess lineage.
            if let Some(namespace) = namespace {
                namespace.admit(pid);
            }
        });
        (None, so, se)
    } else {
        let out = linux_run(root, &argv, |_| {});
        (Some(out.status), out.stdout, out.stderr)
    };
    let alive = host.try_wait().unwrap().is_none();
    let _ = host.kill();
    let _ = host.wait();
    let (so, se) = (String::from_utf8_lossy(&so), String::from_utf8_lossy(&se));
    assert!(
        status.is_none_or(|s| s.success()) && so.contains("ok pid_namespace\n"),
        "{status:?}\nstdout:\n{so}\nstderr:\n{se}"
    );
    assert!(alive, "the host process survived");
}

/// `linux_run` in a new session and process group whose leader, a host
/// shell, has exited and been reaped before the guest starts: its stdout
/// and stderr.
fn orphaned_linux_run(root: &Path, args: &[&str], admit: impl FnOnce(i32)) -> (Vec<u8>, Vec<u8>) {
    let mut sh = Command::new("/bin/sh");
    // The background job waits for a line on the shell's stdin, so it
    // runs only once the leader is gone; `$!` names it.
    sh.args([
        "-c",
        r#"exec 3<&0; { read -r _ <&3; exec "$@" 3<&-; } </dev/null & echo $!"#,
        "sh",
        env!("CARGO_BIN_EXE_linux-run"),
        "--no-cache",
        "--root",
        root.to_str().unwrap(),
    ])
    .args(args)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    // SAFETY: setsid between fork and exec.
    unsafe {
        sh.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    };
    let mut leader = sh.spawn().unwrap();
    let mut go = leader.stdin.take().unwrap();
    let (mut so, se) = (leader.stdout.take().unwrap(), leader.stderr.take().unwrap());
    assert!(leader.wait().unwrap().success());
    let read = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            r.read_to_end(&mut v).unwrap();
            v
        })
    };
    let mut line = [0u8; 16];
    let n = so.read(&mut line).unwrap();
    let pid: i32 = String::from_utf8_lossy(&line[..n]).trim().parse().unwrap();
    admit(pid);
    let (out, err) = (read(Box::new(so)), read(Box::new(se)));
    std::io::Write::write_all(&mut go, b"go\n").unwrap();
    drop(go);
    // Not our child: it is done when its output ends, or killed at the
    // deadline.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !out.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if !out.is_finished() {
        // SAFETY: the guest this test started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    (out.join().unwrap(), err.join().unwrap())
}

/// As `check`, with the binder host that carries a sent socket's record, as
/// in a boot.
fn check_with_binder(name: &str) {
    let Some(root) = root() else { return };
    let binder = format!("dev.aim.test.process-{name}.{}", std::process::id());
    let _server = aim_binder_host::server::Server::start(&binder).expect("binder host");
    let out = linux_run(root, &["--binder", &binder, PROGRAM, name], |_| {});
    assert!(
        out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains(&format!("ok {name}\n")),
        "{name}: {:?}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn socket_inode_owner_is_shared_across_real_guest_fork() {
    check_with_binder("socket_inode_owner_fork");
}

/// A fork child, an execed program and a receiver of SCM_RIGHTS see and
/// change the same socket state as its creator (`struct sock`).
#[test]
fn every_holder_of_a_socket_shares_its_state() {
    check_with_binder("socket_state_shared");
}

/// A shutdown or disconnect in one process reaches the socket's peer, those
/// who send or connect to it and those who wait for it in others.
#[test]
fn a_socket_change_reaches_other_processes() {
    check_with_binder("socket_peer_change");
}

/// Linux retains blocked default-disposition SIGCHLD for synchronous waits,
/// including fork+exec exit before the wait and an explicit SIG_DFL reset.
#[test]
fn default_blocked_sigchld_is_consumed_by_sigtimedwait() {
    check("default_sigchld_sigtimedwait");
}

/// The image's mksh forks, pipes and execs itself; its parent waits for
/// SIGCHLD in `sigsuspend`.
#[test]
fn mksh_runs_a_pipeline() {
    let Some(root) = root() else { return };
    let out = linux_run(
        root,
        &[
            "/system/bin/sh",
            "-c",
            "echo x | /system/bin/sh -c 'read a; echo got $a'; echo done",
        ],
        |_| {},
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "got x\ndone\n");
}

/// A `#!` script as linux-run's program runs its interpreter, as init's
/// execv of a script (otapreopt_slot) does on Linux.
#[test]
fn a_script_runs_as_the_program() {
    let Some(root) = root() else { return };
    let script = root.join("data/local/tmp/program.sh");
    std::fs::write(&script, "#!/system/bin/sh -e\necho \"$0|$1\"\n").unwrap();
    let exec = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&script, exec).unwrap();
    let out = linux_run(root, &["/data/local/tmp/program.sh", "arg"], |_| {});
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "/data/local/tmp/program.sh|arg\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
