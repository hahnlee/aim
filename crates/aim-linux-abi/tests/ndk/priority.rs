//! Thread priority and QoS.

use super::*;

/// The host priority of the thread of `pid` named `name`.
pub(super) fn thread_priority(pid: u32, name: &str) -> Option<i32> {
    const PROC_PIDLISTTHREADS: i32 = 6;
    let mut ids = [0u64; 256];
    // SAFETY: proc_pidinfo into local buffers of the sizes given.
    unsafe {
        let n = libc::proc_pidinfo(
            pid as i32,
            PROC_PIDLISTTHREADS,
            0,
            ids.as_mut_ptr().cast(),
            size_of_val(&ids) as i32,
        );
        for &id in &ids[..n.max(0) as usize / 8] {
            let mut ti: libc::proc_threadinfo = std::mem::zeroed();
            let size = size_of::<libc::proc_threadinfo>() as i32;
            if libc::proc_pidinfo(
                pid as i32,
                libc::PROC_PIDTHREADINFO,
                id,
                (&raw mut ti).cast(),
                size,
            ) == size
                && std::ffi::CStr::from_ptr(ti.pth_name.as_ptr()).to_bytes() == name.as_bytes()
            {
                return Some(ti.pth_priority);
            }
        }
    }
    None
}

/// Background scheduling (a nice value of 10 or more, SCHED_IDLE) lowers
/// the host thread's QoS, and the default brings it back. The priorities
/// are the threads' own whatever nice value linux-run starts at (a shell's
/// background job runs at nice 5).
#[test]
fn background_qos() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_qos");
    let prog = g.build(&clang, "t_qos");
    qos_steps(&g, &prog, 0);
    qos_steps(&g, &prog, 5);
}

/// A peer changes the leader and a worker's nice values and scheduler
/// policy/priority; each target applies them to its actual Darwin thread.
#[test]
fn remote_nice_changes_host_thread_priority() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    remote_nice_steps(&clang, &image, None);
}

/// Remote nice and scheduler changes retain the target's cgroup bounds.
#[test]
fn remote_nice_honors_cgroup_policy() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    for profile in [
        ("cpu.idle", "1", [4, 4, 4, 4, 4], [4, 4, 47, 47, 47, 4]),
        (
            "cpu.shares",
            "512",
            [4, 20, 20, 20, 20],
            [20, 4, 47, 47, 47, 20],
        ),
        (
            "cpu.uclamp.min",
            "60",
            [46, 46, 46, 47, 46],
            [46, 46, 47, 47, 47, 46],
        ),
    ] {
        remote_nice_steps(&clang, &image, Some(profile));
    }
}

fn remote_nice_steps(
    clang: &Path,
    image: &Path,
    profile: Option<(&str, &str, [i32; 5], [i32; 6])>,
) {
    use std::io::{BufRead, Write};
    use std::sync::atomic::{AtomicU32, Ordering};
    let g = Guest::new(image, "t_remote_nice");
    let prog = g.build(clang, "t_remote_nice");
    let step_path = g.runtime.join("data/local/tmp/priority-step");
    std::fs::write(&step_path, [0u8; 4]).unwrap();
    let step_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(step_path)
        .unwrap();
    struct Step(*mut libc::c_void);
    impl Drop for Step {
        fn drop(&mut self) {
            // SAFETY: the mapping below, no longer accessed by the test.
            unsafe { libc::munmap(self.0, 4) };
        }
    }
    // SAFETY: a shared, aligned atomic word backed by the fixture file.
    let step = Step(unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            4,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            step_file.as_raw_fd(),
            0,
        )
    });
    assert_ne!(step.0, libc::MAP_FAILED);
    // SAFETY: this live shared mapping contains an initialized atomic u32.
    let step_word = unsafe { &*step.0.cast::<AtomicU32>() };
    let mut sequence = 0;
    let mut ready = || {
        sequence += 1;
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while step_word.load(Ordering::Acquire) != sequence * 2 - 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "priority step {sequence} timed out"
            );
            std::hint::spin_loop();
        }
        sequence * 2
    };
    if let Some((name, value, _, _)) = profile {
        use aim_storage::cgroup_v1::{Controller, populate};
        let root = g.runtime.join("cpu");
        let group = root.join("policy");
        std::fs::create_dir_all(&group).unwrap();
        populate(Controller::Cpu, &root, None).unwrap();
        populate(Controller::Cpu, &group, Some(&root)).unwrap();
        aim_storage::kernfs::write(group.join(name), value).unwrap();
        let mut map = std::fs::OpenOptions::new()
            .append(true)
            .open(&g.map)
            .unwrap();
        writeln!(map, "cgroup:cpu\t/dev/cpuctl\t{}", root.display()).unwrap();
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_linux-run"));
    command
        .arg("--path-map")
        .arg(&g.map)
        .arg("--cache")
        .arg(&g.cache)
        .arg(&prog);
    if profile.is_some() {
        command.arg("--cgroup");
    }
    struct Target(std::process::Child);
    impl Drop for Target {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    let mut child = Target(command.stdout(Stdio::piped()).spawn().unwrap());
    let mut out = std::io::BufReader::new(child.0.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    let pid: u32 = line
        .trim()
        .strip_prefix("target ")
        .expect(&line)
        .parse()
        .unwrap();
    let mut differences = Vec::new();
    for name in ["main", "worker"] {
        let priorities = profile.map_or([4, 20, 33, 47, 31], |(_, _, priorities, _)| priorities);
        for (nice, want) in [19, 10, -2, -19, 0].into_iter().zip(priorities) {
            line.clear();
            out.read_line(&mut line).unwrap();
            let ack = ready();
            let got = thread_priority(pid, &format!("remote-{name}"));
            if line.trim() != format!("{name} {nice}") || got != Some(want) {
                differences.push(format!("{line:?}: host {got:?}, expected {want}"));
            }
            step_word.store(ack, Ordering::Release);
        }
    }
    for name in ["main", "worker"] {
        let priorities =
            profile.map_or([20, 4, 47, 47, 47, 31], |(_, _, _, priorities)| priorities);
        for ((policy, prio), want) in [(3, 0), (5, 0), (1, 3), (1, 8), (2, 7), (0, 0)]
            .into_iter()
            .zip(priorities)
        {
            line.clear();
            out.read_line(&mut line).unwrap();
            let ack = ready();
            let got = thread_priority(pid, &format!("remote-{name}"));
            if line.trim() != format!("{name} sched {policy} {prio}") || got != Some(want) {
                differences.push(format!("{line:?}: host {got:?}, expected {want}"));
            }
            step_word.store(ack, Ordering::Release);
        }
    }
    let mut rest = String::new();
    out.read_to_string(&mut rest).unwrap();
    assert!(
        child.0.wait().unwrap().success() && rest.contains("PASS"),
        "{rest}"
    );
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

/// t_qos's steps with linux-run started `renice` above this process's
/// nice value.
fn qos_steps(g: &Guest, prog: &str, renice: i32) {
    use std::io::{BufRead, Write};
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let mut command = Command::new(env!("CARGO_BIN_EXE_linux-run"));
    command
        .arg("--path-map")
        .arg(&g.map)
        .arg("--cache")
        .arg(&g.cache)
        .arg(prog)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    // SAFETY: getpriority and setpriority are async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            let nice = libc::getpriority(libc::PRIO_PROCESS, 0);
            if libc::setpriority(libc::PRIO_PROCESS, 0, nice + renice) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    // Darwin's base priorities of the default, utility and background QoS,
    // then of raised threads: the timeshare priority 31 - nice (within
    // 15-47) and the fixed priority 47 of the real-time policies.
    for (step, want) in [
        ("default", 31),
        ("utility", 20),
        ("background", 4),
        ("default", 31),
        ("background", 4),
        ("foreground", 33),
        ("urgent-audio", 47),
        ("fifo", 47),
        ("default", 31),
        ("fifo", 47),
    ] {
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), step);
        assert_eq!(
            thread_priority(child.id(), "qos-worker"),
            Some(want),
            "{step} at nice +{renice}"
        );
        writeln!(stdin).unwrap();
    }
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut out, &mut rest).unwrap();
    assert!(
        child.wait().unwrap().success() && rest.contains("PASS"),
        "{rest}"
    );
}
