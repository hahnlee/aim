//! NDK C tests of the file, socket, event, memory and procfs syscalls, run
//! under `linux-run` with the image's original bionic (`tests/ndk/*.c`).
//!
//! Each program is built with the pinned NDK and run from a
//! writable `/data/local/tmp` through a path map, like a service under
//! guest-init. Skipped when the NDK or the extracted image is missing.

use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

#[path = "ndk/cgroups.rs"]
mod cgroups;
#[path = "ndk/input.rs"]
mod input;
#[path = "ndk/network.rs"]
mod network;
#[path = "ndk/priority.rs"]
mod priority;

/// How long a program may run before it counts as hung and is killed.
const RUN_LIMIT: Duration = Duration::from_secs(300);

fn ndk_clang() -> Option<PathBuf> {
    aim_paths::ndk_clang(35)
}

/// The extracted pinned image (the `image` node of `cargo aim`).
fn image() -> Option<PathBuf> {
    aim_paths::original_image_with("system/build.prop")
}

struct Guest {
    runtime: PathBuf,
    map: PathBuf,
    cache: PathBuf,
}

impl Guest {
    fn new(image: &Path, name: &str) -> Guest {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let runtime = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("n{}-{name}-{id}", std::process::id()));
        let _ = aim_linux_abi::cache::remove_tree(&runtime);
        for d in [
            "data/local/tmp",
            "dev/socket",
            "dev/pts",
            "dev/dma_heap",
            "tmp",
            "kernfs/proc",
            "kernfs/sys",
            "cache",
        ] {
            std::fs::create_dir_all(runtime.join(d)).unwrap();
        }
        // A value init wrote (docs/guest-init-contract.md section 7).
        std::fs::create_dir_all(runtime.join("kernfs/proc/sys/kernel")).unwrap();
        aim_storage::kernfs::create(
            &runtime.join("kernfs/proc/sys/kernel/panic_on_oops"),
            0o644,
            "1\n",
        )
        .unwrap();
        // The kernel log's ring and /proc/kmsg, as guest-init makes them.
        std::fs::write(runtime.join("dev/kmsg"), b"").unwrap();
        aim_storage::kernfs::create(&runtime.join("kernfs/proc/kmsg"), 0o400, b"").unwrap();
        let map = runtime.join("path-map");
        let r = runtime.display();
        std::fs::write(
            &map,
            format!(
                "# aim-guest-init path map v1\nroot\t/\t{}\nrw\t/data\t{r}/data\nrw\t/dev\t{r}/dev\nrw\t/tmp\t{r}/tmp\nkernfs\t/proc\t{r}/kernfs/proc\nkernfs\t/sys\t{r}/kernfs/sys\n",
                image.display()
            ),
        )
        .unwrap();
        let cache = runtime.join("cache");
        Guest {
            runtime,
            map,
            cache,
        }
    }

    /// Build `tests/ndk/NAME.c`, or `NAME.cpp` with a static libc++.
    fn build(&self, clang: &Path, name: &str) -> String {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ndk");
        let mut src = dir.join(format!("{name}.c"));
        let mut cc = Command::new(clang);
        if !src.exists() {
            src = dir.join(format!("{name}.cpp"));
            let mut cxx = clang.as_os_str().to_owned();
            cxx.push("++");
            cc = Command::new(cxx);
            cc.arg("-static-libstdc++");
        }
        let out = self.runtime.join("data/local/tmp").join(name);
        let st = cc
            .args(["-O1", "-D_GNU_SOURCE", "-Wall", "-Werror", "-o"])
            .arg(&out)
            .arg(&src)
            .status()
            .unwrap();
        assert!(st.success(), "compiling {name}");
        format!("/data/local/tmp/{name}")
    }

    /// Show host file `host` at guest path `guest`.
    fn map(&self, guest: &str, host: &Path) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.map)
            .unwrap();
        writeln!(f, "rw\t{guest}\t{}", host.display()).unwrap();
    }

    fn run(&self, args: &[&str]) -> (bool, String) {
        self.run_with(args, Vec::new())
    }

    /// Run with `fds` inherited at 3, 4, ... as guest-init passes sockets.
    fn run_with(&self, args: &[&str], fds: Vec<OwnedFd>) -> (bool, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_linux-run"));
        cmd.arg("--path-map")
            .arg(&self.map)
            .arg("--cache")
            .arg(&self.cache)
            .args(args);
        let raw: Vec<i32> = fds.iter().map(|f| f.as_raw_fd()).collect();
        // SAFETY: only async-signal-safe dup2 between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                // Out of the way first, so no target clobbers a source.
                let mut high = Vec::with_capacity(raw.len());
                for fd in &raw {
                    let h = libc::fcntl(*fd, libc::F_DUPFD, 64);
                    if h < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    high.push(h);
                }
                for (i, fd) in high.iter().enumerate() {
                    if libc::dup2(*fd, 3 + i as i32) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    libc::close(*fd);
                }
                Ok(())
            });
        }
        // Its own process group, so a hung program goes with its children.
        cmd.process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        drop(fds);
        let pid = child.id() as i32;
        let read = |mut r: Box<dyn Read + Send>| {
            std::thread::spawn(move || {
                let mut v = Vec::new();
                let _ = r.read_to_end(&mut v);
                v
            })
        };
        let out = read(Box::new(child.stdout.take().unwrap()));
        let err = read(Box::new(child.stderr.take().unwrap()));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(child.wait().unwrap()));
        let status = rx.recv_timeout(RUN_LIMIT).ok();
        if status.is_none() {
            // SAFETY: the process group this test started.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            let _ = rx.recv();
        }
        let mut text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.join().unwrap()),
            String::from_utf8_lossy(&err.join().unwrap())
        );
        if status.is_none() {
            text += &format!("\n[test] still running after {RUN_LIMIT:?}: killed\n");
        }
        (status.is_some_and(|s| s.success()), text)
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        let _ = aim_linux_abi::cache::remove_tree(&self.runtime);
    }
}

fn check(name: &str, args: &[&str]) {
    check_output(name, args, |_| {});
}

fn native_children(out: &str, count: usize) {
    assert_eq!(
        out.matches("[native-fork] ready pid=").count(),
        count,
        "{out}"
    );
    assert!(!out.contains("[native-fork] fallback"), "{out}");
}

fn check_output(name: &str, args: &[&str], verify: impl FnOnce(&str)) {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, name);
    let prog = g.build(&clang, name);
    let mut argv = vec![prog.as_str()];
    argv.extend_from_slice(args);
    let (ok, out) = g.run(&argv);
    println!("{out}");
    assert!(ok && out.contains("PASS"), "{name} failed:\n{out}");
    verify(&out);
}

#[test]
fn bionic_runtime() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    for variant in [None, Some("control/libc.so"), Some("libc.so")] {
        let guest = Guest::new(&image, "t_bionic");
        if let Some(name) = variant {
            let file = aim_paths::out().join("bionic").join(name);
            let Some(lib) = aim_paths::input(file, "bionic") else {
                return;
            };
            guest.map("/apex/com.android.runtime/lib64/bionic/libc.so", &lib);
        }
        let program = guest.build(&clang, "t_bionic");
        let (ok, out) = guest.run(&[&program]);
        assert!(ok && out.contains("PASS"), "{variant:?}: {out}");

        let cpus = guest.runtime.join("possible");
        std::fs::write(&cpus, "0,2-4,6\n").unwrap();
        guest.map("/sys/devices/system/cpu/possible", &cpus);
        let online = guest.runtime.join("online");
        std::fs::write(&online, "0,2-3\n").unwrap();
        guest.map("/sys/devices/system/cpu/online", &online);
        let (ok, out) = guest.run(&[&program, "redirected"]);
        assert!(ok && out.contains("PASS"), "{variant:?}: {out}");
    }
}

#[test]
fn user_memory_faults() {
    check("t_user_memory", &[]);
}

#[test]
fn events() {
    check("t_event", &[]);
}

#[test]
fn files() {
    check("t_fs", &["/data/local/tmp"]);
}

#[test]
fn file_offsets() {
    check("t_offset", &["/data/local/tmp"]);
}

#[test]
fn posix_record_locks() {
    check("t_posix_locks", &[]);
}

#[test]
fn posix_record_lock_stress() {
    check_output("t_posix_lock_stress", &[], |out| native_children(out, 6));
}

#[test]
fn sqlite_concurrent_create() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_sqlite_create");
    g.map(
        "/data/sqlite-alias",
        &g.runtime.join("data/local/tmp/sqlite-create"),
    );
    let prog = g.build(&clang, "t_sqlite_create");
    let (ok, out) = g.run(&[&prog]);
    println!("{out}");
    assert!(ok && out.contains("PASS"), "{out}");
}

/// Broker transport follows the last device description, including _exit.
#[test]
fn fuse_transport_lifetime() {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_fuse_lifetime");
    let prog = g.build(&clang, "t_fuse_lifetime");
    let registry = g.runtime.join("fuse-sessions");
    let (mut host, guest) = UnixStream::pair().unwrap();
    host.set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let controller = std::thread::spawn(move || {
        let wait_removed = |path: &Path| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while path.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{} leaked",
                    path.display()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let session = || {
            let entries = std::fs::read_dir(&registry)
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(entries.len(), 1);
            PathBuf::from(String::from_utf8(std::fs::read(entries[0].path()).unwrap()).unwrap())
        };
        let mut command = [0];
        host.read_exact(&mut command).unwrap();
        assert_eq!(command, *b"d");
        let first = session();
        assert!(first.join("c.sock").exists());
        host.write_all(b"d").unwrap();
        host.read_exact(&mut command).unwrap();
        assert_eq!(command, *b"c");
        wait_removed(&first);
        host.write_all(b"c").unwrap();
        host.read_exact(&mut command).unwrap();
        assert_eq!(command, *b"e");
        // The short-lived second session's reaper may still be retiring.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::fs::read_dir(&registry).unwrap().count() != 1 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let exiting = session();
        assert!(exiting.join("c.sock").exists());
        host.write_all(b"e").unwrap();
        wait_removed(&exiting);
    });
    let (ok, out) = g.run_with(&[&prog], vec![guest.into()]);
    controller.join().unwrap();
    println!("{out}");
    assert!(ok && out.contains("PASS"), "t_fuse_lifetime failed:\n{out}");
}

#[test]
fn pseudo_terminals() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let guest = Guest::new(&image, "t_pty");
    let program = guest.build(&clang, "t_pty");
    for args in [
        vec![program.as_str()],
        vec![program.as_str(), "--allocate-close"],
    ] {
        let (ok, output) = guest.run(&args);
        println!("{output}");
        assert!(
            ok && output.contains("PASS"),
            "PTY owner process lifecycle failed: {output}"
        );
        if args.len() == 1 {
            native_children(&output, 7);
        }
    }
}

#[test]
fn pseudo_terminal_exec_hangup() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let guest = Guest::new(&image, "t_pty_exec");
    let program = guest.build(&clang, "t_pty");
    // The child replaces all stdio with the PTY slave before exec. Keep
    // the exec-path evidence on a hidden fd, outside that descriptor set.
    let log = guest.runtime.join("exec-trace");
    let diagnostics = std::fs::File::create(&log).unwrap();
    let (ok, mut output) = guest.run_with(
        &["--trace", "--diag-fd", "3", &program, "--exec-hangup"],
        vec![diagnostics.into()],
    );
    output.push_str(&std::fs::read_to_string(&log).unwrap());
    assert!(
        ok && output.contains("PASS"),
        "PTY exec hangup failed: {output}"
    );
    assert!(
        output.contains("stage=relaunch.host-exec"),
        "host exec was not exercised: {output}"
    );
    assert!(
        output.contains("stage=in-place.close-on-exec"),
        "in-place exec was not exercised: {output}"
    );
}

#[test]
fn memory() {
    check("t_mem", &[]);
}

/// RLIMIT_AS and RLIMIT_DATA count the guest's mappings (#270).
#[test]
fn memory_limits() {
    check("t_rlimit", &[]);
}

#[test]
fn procfs() {
    check("t_proc", &["two", "args"]);
}

/// ptrace, process_vm_readv/writev and another process's `/proc`, as
/// debuggerd's crash_dump uses them.
/// Inherited kernel files keep their owners rather than becoming content files.
#[test]
fn kernel_knob_inheritance() {
    check("t_knob", &[]);
}

#[test]
fn ptrace() {
    check("t_ptrace", &[]);
}

#[test]
fn ptrace_clone_events_stress() {
    check("t_ptrace", &["--trace-clone-events", "1000"]);
}

#[test]
fn ptrace_clone_events_delayed_wait() {
    check("t_ptrace", &["--trace-clone-events", "8", "300000"]);
}

#[test]
fn proc_mem() {
    check("t_proc_mem", &[]);
}

#[test]
fn posix_timers() {
    check("t_timer", &[]);
}

#[test]
fn cpu_timers() {
    check("t_cpu_timer", &[]);
}

#[test]
fn interval_timers() {
    check_output("t_itimer", &[], |out| native_children(out, 3));
}

/// A process that dies of a fault its crash handler took (debuggerd's,
/// installed by the linker) is reported by the layer: signal, fault
/// address, and pc and lr with their mappings.
#[test]
fn fatal_fault_report() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_crash");
    let prog = g.build(&clang, "t_crash");
    let (ok, out) = g.run(&[prog.as_str()]);
    println!("{out}");
    assert!(!ok && out.contains("crashing"), "{out}");
    assert!(
        out.contains("fatal signal 11 after the guest's handler")
            && out.contains("fault addr 0x104")
            && out.contains("(/data/local/tmp/t_crash+"),
        "no fault report:\n{out}"
    );
}

#[test]
fn task_ids() {
    check("t_tid", &[]);
}

#[test]
fn clocks() {
    check("t_clock", &[]);
}

#[test]
fn ashmem() {
    check("t_ashmem", &[]);
}

#[test]
fn dma_buf() {
    check("t_dmabuf", &[]);
}

#[test]
fn audio_rings() {
    check("t_audio", &[]);
}

#[test]
fn jit() {
    check("t_jit", &[]);
}

#[test]
fn memfd_broker() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let guest = Guest::new(&image, "memfd_broker");
    let program = guest.build(&clang, "t_memfd");
    let name = format!("dev.aim.test.extent.{}", std::process::id());
    let _server = aim_binder_host::server::Server::start(&name).unwrap();
    let (ok, out) = guest.run(&["--binder", &name, &program, "--transfer"]);
    println!("{out}");
    assert!(
        ok && out.contains("ok daemon_description")
            && out.contains("ok executable_transfer")
            && out.contains("PASS"),
        "{out}"
    );
}

#[test]
fn memfd() {
    check("t_memfd", &["--transfer"]);
}

#[test]
fn memfd_exec_with_and_without_a_live_descriptor() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let name = format!("dev.aim.test.memfd.exec.{}", std::process::id());
    let _server = aim_binder_host::server::Server::start(&name).unwrap();
    let guest = Guest::new(&image, "memfd_exec");
    let program = guest.build(&clang, "t_memfd");
    for (mode, stage) in [
        ("--closed", "stage=in-place.close-on-exec"),
        ("--open", "stage=relaunch.host-exec"),
    ] {
        let (ok, out) = guest.run(&["--binder", &name, "--trace", &program, mode]);
        assert!(
            ok && out.contains("PASS") && out.contains(stage),
            "daemon {mode}: {out}"
        );
        let (ok, out) = guest.run(&["--trace", &program, mode]);
        assert!(
            ok && out.contains("PASS") && out.contains(stage),
            "{mode}: {out}"
        );
    }
}

/// vm.memfd_noexec at each scope, as init would write it.
#[test]
fn memfd_noexec() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_memfd_noexec");
    let vm = g.runtime.join("kernfs/proc/sys/vm");
    std::fs::create_dir_all(&vm).unwrap();
    let prog = g.build(&clang, "t_memfd");
    for scope in ["0", "1", "2"] {
        aim_storage::kernfs::create(&vm.join("memfd_noexec"), 0o644, []).unwrap();
        aim_storage::kernfs::write(vm.join("memfd_noexec"), format!("{scope}\n")).unwrap();
        let (ok, out) = g.run(&[&prog, "--noexec", scope]);
        println!("{out}");
        assert!(
            ok && out.contains("PASS"),
            "t_memfd_noexec {scope} failed:\n{out}"
        );
    }
}

/// fs.protected_hardlinks off, the kernel's default, and on (#779).
#[test]
fn protected_hardlinks() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_hardlink");
    let fs = g.runtime.join("kernfs/proc/sys/fs");
    std::fs::create_dir_all(&fs).unwrap();
    let prog = g.build(&clang, "t_hardlink");
    for value in ["0", "1"] {
        aim_storage::kernfs::create(&fs.join("protected_hardlinks"), 0o644, []).unwrap();
        aim_storage::kernfs::write(fs.join("protected_hardlinks"), format!("{value}\n")).unwrap();
        let (ok, out) = g.run(&[&prog, "/data/local/tmp", value]);
        println!("{out}");
        assert!(
            ok && out.contains("PASS"),
            "t_hardlink {value} failed:\n{out}"
        );
    }
}

/// Extended attributes' permission rules (xattr_permission, #780).
#[test]
fn extended_attribute_permissions() {
    check("t_xattr", &["/data/local/tmp"]);
}

/// preadv2/pwritev2's offsets and RWF flags (#1205).
#[test]
fn vectored_positional_flags() {
    check("t_rwf", &["/data/local/tmp"]);
}

/// A TCP connection's shutdowns as tcp_poll reports them (#1333).
#[test]
fn tcp_shutdown_readiness() {
    check("t_tcphup", &[]);
}

/// A TCP socket after a failed connect (#3609).
#[test]
fn connect_failed() {
    check("t_connect_failed", &[]);
}

/// A non-blocking pipe's writes of up to PIPE_BUF bytes (#3603).
#[test]
fn pipe_buf() {
    check("t_pipe_buf", &[]);
}

/// Writers of one pipe or FIFO that race (#3619).
#[test]
fn pipe_atomic() {
    check("t_pipe_atomic", &[]);
}

/// What madvise says a fork child gets, with both ways to fork (#3610).
#[test]
fn fork_advice() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let guest = Guest::new(&image, "t_fork_advice");
    let program = guest.build(&clang, "t_fork_advice");
    for args in [&[program.as_str()][..], &["--spawn-forks", &program]] {
        let (ok, out) = guest.run(args);
        println!("{out}");
        assert!(ok && out.contains("PASS"), "{args:?} failed:\n{out}");
    }
}

/// Anonymous mapping names in maps and smaps (#1993).
#[test]
fn anonymous_mapping_names() {
    check("t_vma_name", &[]);
}

#[test]
fn netlink_audit_and_generic() {
    check("t_nlfamilies", &[]);
}

#[test]
fn netlink_user_unicast() {
    check_output("t_nlunicast", &[], |out| native_children(out, 3));
}

#[test]
fn ip_receive_options() {
    check("t_ipopts", &[]);
}

/// SO_SNDBUF/SO_RCVBUF and their FORCE forms as socket(7) describes them
/// (#369).
#[test]
fn socket_buffer_sizes() {
    check("t_sockbuf", &[]);
}

/// Names Linux gives AF_UNIX sockets that have none (#3546).
#[test]
fn unix_autobind() {
    check("t_autobind", &[]);
}

/// Epolls shared between processes and watched edge-triggered: a poll of one
/// finds only what is still ready.
#[test]
fn shared_epolls() {
    check("t_epoll_shared", &[]);
}

/// The lines each kind of file adds to its fdinfo (#3496).
#[test]
fn file_lines_of_fdinfo() {
    check("t_fdinfo", &[]);
}

/// Which events waitid reports, and of whom (#3555).
#[test]
fn child_events() {
    check("t_wait", &[]);
}

/// Pidfds of a zombie that another process reaps (#2793).
#[test]
fn zombie_pidfds() {
    check("t_pidfd_zombie", &[]);
}

/// eventfd, timerfd and signalfd passed over a socket (#3580).
#[test]
fn files_over_scm_rights() {
    check("t_scm_files", &[]);
}

/// The working directory through renames, removal, fork and exec (#3591).
#[test]
fn working_directory() {
    check("t_cwd", &[]);
}

/// Another process's files opened through its pidfd (#3577).
#[test]
fn files_of_a_pidfd() {
    check("t_pidfd_getfd", &[]);
}

/// The timeouts of accept and connect (#3568).
#[test]
fn socket_timeouts() {
    check("t_sock_timeout", &[]);
}

/// Sockets that processes share while others look at them (#3566).
#[test]
fn shared_sockets() {
    check("t_shared_sockets", &[]);
}

/// Faults that meet a signal (#3562).
#[test]
fn faults_and_signals() {
    check("t_fault_signal", &[]);
}

/// The timeouts of poll, select and epoll (#3560).
#[test]
fn wait_timeouts() {
    check("t_wait_timeout", &[]);
}

/// FUTEX_WAKE of waiters in other processes: counts and bitsets (#3554).
#[test]
fn shared_futex_counts() {
    check("t_futex_shared", &[]);
}

/// Signals that arrive while a thread enters a blocking call (#3451).
#[test]
fn signals_before_a_wait() {
    check("t_signal_wait", &[]);
}

/// Path sockets' owners and permissions as unix(7) describes them (#778).
#[test]
fn unix_socket_permissions() {
    check("t_unixperm", &["/data/local/tmp"]);
}

/// FIONREAD on framed AF_UNIX and netlink sockets, as Linux answers it
/// (#371).
#[test]
fn socket_queued_bytes() {
    check("t_fionread", &[]);
}

/// The derived image's lmkd answers ActivityManager's protocol, with the
/// host-call module `memory` as its pressure source.
#[test]
fn lmkd() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let Some(lmkd) = aim_paths::input(aim_paths::daemon_bin("lmkd"), "daemon/lmkd") else {
        return;
    };
    let g = Guest::new(&image, "t_lmkd");
    let prog = g.build(&clang, "t_lmkd");
    std::fs::copy(&lmkd, g.runtime.join("data/local/tmp/lmkd")).unwrap();
    let (ok, out) = g.run(&[&prog, "/data/local/tmp/lmkd"]);
    println!("{out}");
    assert!(ok && out.contains("PASS"), "t_lmkd failed:\n{out}");
    native_children(&out, 2);
}

/// A zip whose members are stored, each one's data aligned to `align`
/// with padding in its local header's extra field (as zipalign does).
fn stored_zip(members: &[(&str, &[u8])], align: usize) -> Vec<u8> {
    let (mut out, mut dir) = (Vec::new(), Vec::new());
    for &(name, data) in members {
        let header = out.len() as u32;
        let pad = (align - (out.len() + 30 + name.len()) % align) % align;
        let sizes = [(data.len() as u32).to_le_bytes(); 2].concat();
        out.extend_from_slice(b"PK\x03\x04\x0a\0\0\0\0\0\0\0\0\0\0\0\0\0");
        out.extend_from_slice(&sizes);
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&(pad as u16).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.resize(out.len() + pad, 0);
        out.extend_from_slice(data);
        dir.extend_from_slice(b"PK\x01\x02\x0a\0\x0a\0\0\0\0\0\0\0\0\0\0\0\0\0");
        dir.extend_from_slice(&sizes);
        dir.extend_from_slice(&(name.len() as u16).to_le_bytes());
        dir.extend_from_slice(&[0; 12]);
        dir.extend_from_slice(&header.to_le_bytes());
        dir.extend_from_slice(name.as_bytes());
    }
    let dir_at = out.len() as u32;
    out.extend_from_slice(&dir);
    out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    out.extend_from_slice(&[(members.len() as u16).to_le_bytes(); 2].concat());
    out.extend_from_slice(&(dir.len() as u32).to_le_bytes());
    out.extend_from_slice(&dir_at.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

/// A native library loaded straight from an APK (stored, page-aligned):
/// its code is rewritten at load time, and the sites found in the first
/// process are kept in the translation cache for the next ones.
#[test]
fn apk_library() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_apklib");
    let prog = g.build(&clang, "t_apklib");
    let so = g.runtime.join("libapk.so");
    let st = Command::new(&clang)
        .args(["-O1", "-shared", "-fPIC", "-Wall", "-Werror", "-o"])
        .arg(&so)
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ndk/apk_lib.c"))
        .status()
        .unwrap();
    assert!(st.success(), "compiling apk_lib.c");
    let apk = stored_zip(
        &[
            ("classes.dex", b"dex\n035\0"),
            ("lib/arm64-v8a/libapk.so", &std::fs::read(&so).unwrap()),
        ],
        16384,
    );
    let at = apk.windows(4).position(|w| w == b"\x7fELF").unwrap() as u64;
    let host = g.runtime.join("data/local/tmp/app.apk");
    std::fs::write(&host, &apk).unwrap();
    // Neither fd went through guest open. The same sites must be found
    // in the standalone ELF and at their relocated offsets in the APK.
    let sites_at = |path: &Path, offset| {
        let file = std::fs::File::open(path).unwrap();
        let aim_linux_abi::xrt::ExecSource::LoadTime(Some(sites)) =
            aim_linux_abi::xrt::exec_source(file.as_raw_fd(), offset)
        else {
            panic!("missing sites for {}", path.display());
        };
        sites
    };
    let plain = sites_at(&so, 0);
    let embedded = sites_at(&host, at);
    assert!(!plain.sites.is_empty());
    assert_eq!(plain.sites.len(), embedded.sites.len());
    for (&(offset, kind, rt), &actual) in plain.sites.iter().zip(&embedded.sites) {
        assert_eq!((at + offset, kind, rt), actual);
    }

    for run in 0..2 {
        let (ok, out) = g.run(&[&prog, "/data/local/tmp/app.apk!/lib/arm64-v8a/libapk.so"]);
        println!("{out}");
        assert!(
            ok && out.contains("PASS"),
            "t_apklib (run {run}) failed:\n{out}"
        );
        // The first run recorded the library's sites: the svc and the
        // thread pointer read.
        let cache = aim_linux_abi::cache::Cache::new(&g.cache);
        let stat = aim_linux_abi::cache::FileStat::of_path(&host).unwrap();
        let member = aim_linux_abi::cache::member_path(&std::fs::canonicalize(&host).unwrap(), at);
        let sites = cache
            .lookup_sites(&member, &stat)
            .expect("the library's sites");
        assert!(sites.len() >= 2, "{sites:?}");
    }
}

unsafe extern "C" {
    fn pthread_fchdir_np(fd: libc::c_int) -> libc::c_int;
}

/// An AF_UNIX socket bound at `dir/name` by its short name, as guest-init
/// binds (the host path may exceed `sun_path`).
fn bind_in(dir: &Path, name: &str, ty: i32) -> OwnedFd {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).unwrap();
    // SAFETY: a fresh socket, bound with this thread's cwd set to `dir`.
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, ty, 0);
        assert!(fd >= 0);
        let dfd = libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
        assert_eq!(pthread_fchdir_np(dfd), 0);
        let mut a: libc::sockaddr_un = std::mem::zeroed();
        a.sun_family = libc::AF_UNIX as u8;
        for (i, b) in name.bytes().enumerate() {
            a.sun_path[i] = b as libc::c_char;
        }
        let r = libc::bind(
            fd,
            (&a as *const libc::sockaddr_un).cast(),
            std::mem::size_of_val(&a) as u32,
        );
        pthread_fchdir_np(-1);
        libc::close(dfd);
        assert_eq!(r, 0, "bind {name}");
        OwnedFd::from_raw_fd(fd)
    }
}

#[test]
fn inherited_init_sockets() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_inherit");
    let prog = g.build(&clang, "t_inherit");
    // What guest-init's CreateSocket does for logd's socket lines.
    let dir = g.runtime.join("dev/socket");
    let logdr = bind_in(&dir, "logdr", libc::SOCK_STREAM);
    // SAFETY: listen on our socket.
    assert_eq!(unsafe { libc::listen(logdr.as_raw_fd(), 8) }, 0);
    let logdw = bind_in(&dir, "logdw", libc::SOCK_DGRAM);
    std::fs::write(
        g.runtime.join("sockets"),
        "logd\t/dev/socket/logdr\tseqpacket\tstream\t-\tlisten\nlogd\t/dev/socket/logdw\tdgram\tdgram\tpasscred\t-\n",
    )
    .unwrap();
    let (ok, out) = g.run_with(&[&prog], vec![logdr, logdw]);
    println!("{out}");
    assert!(ok && out.contains("PASS"), "t_inherit failed:\n{out}");
}

#[path = "ndk/log_ingress.rs"]
mod log_ingress;
