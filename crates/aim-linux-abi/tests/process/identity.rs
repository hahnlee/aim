//! What other processes see of a process.

use super::*;

/// SIGCHLD carries the child's pid, uid and fatal signal when the parent
/// reaps it before the signal is routed (#2804).
#[test]
fn sigchld_reports_a_child_reaped_before_it() {
    check("sigchld_after_reap");
}

#[test]
fn other_processes_ids_in_proc_and_siginfo() {
    check("peer_ids");
}

/// Another process's command line as its memory holds it, its comm, and
/// its threads under /proc/<pid>/task and /proc/<tid> (#238, #379).
#[test]
fn other_processes_names_and_threads_in_proc() {
    let Some(root) = root() else { return };
    // Keep the layer's trace apart from guest stderr: #1913 once exited
    // with status 1 and neither guest output stream explained why.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let log = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("other-procs-{}-{stamp}.log", std::process::id()));
    let diagnostics = std::fs::File::create_new(&log).unwrap();
    let fd = diagnostics.as_raw_fd();
    let out = linux_run(
        root,
        &["--trace", "--diag-fd", "3", PROGRAM, "other_procs"],
        |command| {
            // SAFETY: only async-signal-safe fd operations before exec.
            unsafe {
                command.pre_exec(move || {
                    if libc::dup2(fd, 3) < 0 || libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        },
    );
    drop(diagnostics);
    let trace = std::fs::read_to_string(&log).unwrap();
    assert!(
        out.status.success()
            && out.stdout.ends_with(b"ok other_procs\n")
            && trace.contains("[linux] exit_group"),
        "other_procs: {:?}\nstdout:\n{}\nstderr:\n{}\nlayer log ({}):\n{trace}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
        log.display(),
    );
    std::fs::remove_file(log).unwrap();
}

/// A process's entry is rewritten in place on each credential change, and
/// never read half done.
#[test]
fn credential_changes_are_seen_whole() {
    check("entry_rewrites");
}

#[test]
fn identity_files_inherited_env_and_fds_reach_the_guest() {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    let Some(root) = root() else { return };
    let namespace = NativeNamespace::new("identity");
    let id = namespace.directory.join("svc");
    let locator = namespace.directory.join("posix-control-owner");
    std::fs::write(
        &id,
        "# aim-guest-init identity v1\nservice\tsvc\nuid\t1000\ngid\t1001\ngroups\t3003 1065\n\
         cap_effective\t0x30c0\ncap_permitted\t0x30c0\ncap_inheritable\t0x30c0\n\
         cap_ambient\t0x30c0\ncap_bounding\t0x30c0\nseclabel\t\npriority\t10\n\
         oom_score_adj\t-1000\nrlimit\t13\t40\t40\n",
    )
    .unwrap();
    // Identity files have no guest path in guest-init's path map. Read the
    // live child's entry natively while the guest holds it at a barrier.
    let (mut observer, inherited) = UnixStream::pair().unwrap();
    observer
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let table = namespace.directory.join("by-pid");
    let observation = std::thread::spawn(move || -> std::io::Result<_> {
        let mut pid = [0; 4];
        observer.read_exact(&mut pid)?;
        let entry = table.join(i32::from_ne_bytes(pid).to_string());
        let text = aim_storage::process_identity::with_entry(&entry, str::to_owned);
        // Release even if reading failed, so the guest can reap its child.
        observer.write_all(b"g")?;
        Ok((entry, text))
    });
    let id_arg = id.to_str().unwrap().to_string();
    let out = linux_run(
        root,
        &[
            "--identity",
            &id_arg,
            "--posix-control",
            locator.to_str().unwrap(),
            "--inherit-env",
            PROGRAM,
            "identity_file",
        ],
        |c| {
            c.env_clear().env("ANDROID_SOCKET_test", "3");
            let fd = inherited.as_raw_fd();
            // SAFETY: only async-signal-safe calls between fork and exec.
            unsafe {
                c.pre_exec(move || {
                    if libc::dup2(fd, 3) < 0 || libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                })
            };
        },
    );
    drop(inherited);
    let observed = observation.join().unwrap();
    let (so, se) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        out.status.success() && so.contains("ok identity_file\n"),
        "{:?}\nstdout:\n{so}\nstderr:\n{se}",
        out.status
    );
    let (entry, text) = observed.unwrap();
    let text = text.unwrap();
    assert!(
        text.contains("\nuid\t10057\n") && text.contains("\ngroups\t3003 1065\n"),
        "entry {text:?}"
    );
    assert_eq!(
        aim_storage::process_identity::with_entry(&entry, |_| ())
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound,
        "entry removed at exit: {}",
        entry.display()
    );
}
