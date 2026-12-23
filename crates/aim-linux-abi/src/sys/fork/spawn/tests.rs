use super::*;

#[test]
fn reservation_keeps_transfer_order_and_excludes_guest_targets() {
    let fds = [(7, false, 0), (11000, true, 0), (4, true, 0)];
    let transfers = [(8, 11000), (9, 6), (10, 7), (11, 12000), (12, 3)];
    let text = reservation_text(&[4], &fds, &transfers, &[]).unwrap();
    assert_eq!(text.to_bytes(), b"4;8:11000,11:12000;6,12000,3");
}

#[test]
fn missing_inherited_descriptor_fails_flag_restore() {
    assert_eq!(restore_descriptor_flags(-1, false, 0), Err(errno::EBADF));
}

#[test]
fn process_exit_waits_for_child_readiness() {
    let pending = Pending::begin();
    let (entered, entered_rx) = std::sync::mpsc::channel();
    let (returned, returned_rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        entered.send(()).unwrap();
        wait_handovers();
        returned.send(()).unwrap();
    });
    entered_rx.recv().unwrap();
    assert!(
        returned_rx.recv_timeout(Duration::from_millis(30)).is_err(),
        "exit escaped before child readiness"
    );
    drop(pending);
    returned_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    thread.join().unwrap();
}

#[test]
fn child_exit_before_hello_rejects_fork() {
    let port = new_port().unwrap();
    let exe = CString::new("/usr/bin/true").unwrap();
    let argv = [exe.as_ptr(), std::ptr::null()];
    let pid = spawn_program(&exe, &argv, &[], port).unwrap();
    let snap = Snapshot {
        regions: Vec::new(),
        entries: Vec::new(),
    };
    let result = serve(port, snap, Vec::new(), None);
    reap_unpublished(pid);
    assert_eq!(result, Err(-(errno::EIO as i64)));
    // SAFETY: the failed handover owns no waitable child any more.
    assert_eq!(
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
        -1
    );
    assert_eq!(errno::last(), errno::from_darwin(libc::ECHILD));
}

#[test]
#[ignore = "child runner with an inherited fork port"]
fn exit_after_receiving_state() {
    let state = receive().unwrap();
    assert_eq!(state.blob, b"state");
    assert_eq!(state.entries.len(), 1);
    // Drop the port without sending READY, as a failed restore does.
}

#[test]
fn child_exit_before_ready_rejects_fork() {
    use std::os::unix::ffi::OsStrExt;
    let exe = CString::new(std::env::current_exe().unwrap().as_os_str().as_bytes()).unwrap();
    let args = [
        exe.clone(),
        CString::new("--exact").unwrap(),
        CString::new("sys::fork::spawn::tests::exit_after_receiving_state").unwrap(),
        CString::new("--ignored").unwrap(),
    ];
    let mut argv: Vec<_> = args.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    let port = new_port().unwrap();
    let entry = new_port().unwrap();
    let pid = spawn_program(&exe, &argv, &[], port).unwrap();
    let snap = Snapshot {
        regions: Vec::new(),
        entries: vec![entry],
    };
    let result = serve(port, snap, b"state".to_vec(), None);
    let mut status = 0;
    // SAFETY: only the receive right to our test entry remains here.
    unsafe { mach_port_mod_refs(task(), entry, MACH_PORT_RIGHT_RECEIVE, -1) };
    // SAFETY: wait for our test child and require its assertions to pass.
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    assert_eq!(status, 0);
    assert_eq!(result, Err(-(errno::EIO as i64)));
}

#[test]
fn rejected_native_ready_ack_cannot_reach_resume() {
    let port = new_port().unwrap();
    let receiver = std::thread::spawn(move || {
        let mut message = Received {
            msg: Ready::default(),
            trailer: [0; 128],
        };
        let result = unsafe {
            mach_msg(
                &mut message.msg.header,
                MACH_RCV_MSG | MACH_RCV_TIMEOUT,
                0,
                std::mem::size_of::<Received<Ready>>() as u32,
                port,
                HANDOVER_TIMEOUT_MS,
                0,
            )
        };
        assert_eq!(result, 0);
        assert_eq!(message.msg.header.id, READY);
        let mut ack = ReadyAck {
            header: Header {
                bits: MACH_MSG_TYPE_MOVE_SEND_ONCE,
                size: std::mem::size_of::<ReadyAck>() as u32,
                remote: message.msg.header.remote,
                id: READY_ACK,
                ..Header::default()
            },
            error: crate::errno::EPERM,
        };
        assert_eq!(
            unsafe {
                mach_msg(
                    &mut ack.header,
                    MACH_SEND_MSG,
                    std::mem::size_of::<ReadyAck>() as u32,
                    0,
                    0,
                    0,
                    0,
                )
            },
            0
        );
    });
    let result = confirm_ready(port, 77);
    receiver.join().unwrap();
    assert!(result.unwrap_err().contains("errno 1"));
    unsafe {
        mach_port_deallocate(task(), port);
        mach_port_mod_refs(task(), port, MACH_PORT_RIGHT_RECEIVE, -1);
    }
}

fn faults() -> i64 {
    // SAFETY: getrusage into a local.
    unsafe {
        let mut r: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut r);
        r.ru_minflt
    }
}

fn touch(at: u64, len: u64) {
    for o in (0..len).step_by(16384) {
        // SAFETY: reading a mapped page.
        unsafe { std::ptr::read_volatile((at + o) as *const u8) };
    }
}

/// A fork child's mapping of shared code keeps its pages mapped, and
/// the parent's, from one touch to the next (#444).
#[test]
fn shared_code_stays_mapped() {
    let len = 8 * 16384;
    let path = std::env::temp_dir().join(format!("aim-fork-code-{}", std::process::id()));
    std::fs::write(&path, vec![0xc0u8; len as usize]).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    // SAFETY: fresh mappings of our own file; each is unmapped below.
    unsafe {
        use std::os::fd::AsRawFd;
        let code = libc::mmap(
            std::ptr::null_mut(),
            len as usize,
            libc::PROT_READ,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        ) as u64;
        assert_eq!(
            libc::mprotect(
                code as *mut _,
                len as usize,
                libc::PROT_READ | libc::PROT_EXEC
            ),
            0
        );
        let rx = VM_PROT_READ | VM_PROT_EXECUTE;
        let (mut size, mut e) = (len, 0);
        assert_eq!(
            mach_make_memory_entry_64(
                task(),
                &mut size,
                code,
                rx | MAP_MEM_VM_SHARE,
                &mut e,
                0
            ),
            0
        );
        let mut view = 0;
        assert_eq!(
            map_entry(
                &mut view,
                len,
                VM_FLAGS_ANYWHERE,
                e,
                rx,
                rx,
                VM_INHERIT_SHARE
            ),
            0
        );
        mach_port_deallocate(task(), e);
        touch(code, len);
        touch(view, len);
        let before = faults();
        let rounds = 4;
        for _ in 0..rounds {
            touch(code, len);
            touch(view, len);
        }
        let refaults = faults() - before;
        mach_vm_deallocate(task(), view, len);
        libc::munmap(code as *mut _, len as usize);
        // A few of the test's own, not one per page and round.
        assert!(refaults < rounds * 2, "{refaults} refaults");
    }
}
