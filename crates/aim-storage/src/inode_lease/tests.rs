use super::*;
struct Fixture {
    path: PathBuf,
    file: File,
    inode: Inode,
}
impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "aim-inode-lease-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path.join("source"))
            .unwrap();
        let inode = Inode::open(&path.join("locks"), file.as_fd()).unwrap();
        Self { path, file, inode }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.path).unwrap();
    }
}
pub(crate) fn isolated_fork_fixture(name: &str, marker: &str) -> bool {
    if std::env::args().any(|arg| arg == marker) {
        return false;
    }
    use std::{ffi::CString, io::Read, os::unix::ffi::OsStrExt};
    let executable =
        CString::new(std::env::current_exe().unwrap().as_os_str().as_bytes()).unwrap();
    let arguments = [
        executable.clone(),
        CString::new("--exact").unwrap(),
        CString::new(name).unwrap(),
        CString::new("--skip").unwrap(),
        CString::new(marker).unwrap(),
        CString::new("--nocapture").unwrap(),
    ];
    let mut argv = arguments
        .iter()
        .map(|arg| arg.as_ptr() as *mut libc::c_char)
        .collect::<Vec<_>>();
    argv.push(std::ptr::null_mut());
    let environment = [std::ptr::null_mut::<libc::c_char>()];
    let output = pipe();
    let mut pid = 0;
    struct Spawn {
        attributes: libc::posix_spawnattr_t,
        actions: libc::posix_spawn_file_actions_t,
    }
    impl Drop for Spawn {
        fn drop(&mut self) {
            unsafe {
                if !self.actions.is_null() {
                    libc::posix_spawn_file_actions_destroy(&mut self.actions);
                }
                if !self.attributes.is_null() {
                    libc::posix_spawnattr_destroy(&mut self.attributes);
                }
            }
        }
    }
    let mut spawn = Spawn {
        attributes: std::ptr::null_mut(),
        actions: std::ptr::null_mut(),
    };
    // Darwin's default excludes foreign descriptors before the child starts,
    // including non-CLOEXEC recvmsg aliases held by concurrent fixtures.
    unsafe {
        assert_eq!(libc::posix_spawnattr_init(&mut spawn.attributes), 0);
        assert_eq!(libc::posix_spawn_file_actions_init(&mut spawn.actions), 0);
        assert_eq!(
            libc::posix_spawnattr_setflags(
                &mut spawn.attributes,
                libc::POSIX_SPAWN_CLOEXEC_DEFAULT as i16
            ),
            0
        );
        assert_eq!(
            libc::posix_spawn_file_actions_adddup2(
                &mut spawn.actions,
                output[1].as_raw_fd(),
                1
            ),
            0
        );
        assert_eq!(
            libc::posix_spawn_file_actions_adddup2(
                &mut spawn.actions,
                output[1].as_raw_fd(),
                2
            ),
            0
        );
        assert_eq!(
            libc::posix_spawn(
                &mut pid,
                executable.as_ptr(),
                &spawn.actions,
                &spawn.attributes,
                argv.as_ptr(),
                environment.as_ptr()
            ),
            0
        );
    }
    drop(spawn);
    let mut child = OwnedChild(Some(pid));
    let [reader, writer] = output;
    drop(writer);
    let mut bytes = vec![];
    File::from(reader).read_to_end(&mut bytes).unwrap();
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    child.0 = None;
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "isolated fork fixture failed: {text}"
    );
    assert!(
        text.contains(marker),
        "isolated fork fixture did not execute: {text}"
    );
    true
}
struct OwnedChild(Option<i32>);
impl Drop for OwnedChild {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
        }
    }
}
fn busy<T>(result: io::Result<T>) {
    assert_eq!(result.err().unwrap().raw_os_error(), Some(libc::EBUSY));
}
#[test]
fn owner_tracks_aliases_authenticates_imports_and_fails_closed() {
    const MARKER: &str = "INODE_OWNER_ALIASES_FIXTURE_EXECUTED";
    if isolated_fork_fixture(
        "inode_lease::tests::owner_tracks_aliases_authenticates_imports_and_fails_closed",
        MARKER,
    ) {
        return;
    }
    let f = Fixture::new();
    let store = Arc::new(
        crate::fsverity::Store::new(&f.path.join("proof"), &f.path.join("locks")).unwrap(),
    );
    let server = crate::verity_control::RunningServer::start_private_with_store(
        std::time::Duration::from_secs(2),
        store,
    )
    .unwrap();
    let locator = f.path.join("verity-control-owner");
    OwnerConfig {
        endpoint: server.endpoint().to_owned(),
        process: server.process,
    }
    .write(&locator)
    .unwrap();
    let inode = &f.inode;
    let other = File::create(f.path.join("other")).unwrap();
    let other = Inode::open(inode.directory(), other.as_fd()).unwrap();
    let writer = inode.admission().unwrap().writer().unwrap();
    writer.check_live().unwrap();
    const F_GETNOSIGPIPE: i32 = 74;
    assert_eq!(
        unsafe { libc::fcntl(writer.descriptor().as_raw_fd(), F_GETNOSIGPIPE) },
        1
    );
    assert!(
        other
            .adopt_private_writer(writer.try_clone().unwrap().into_private_fd())
            .is_err()
    );
    let alias = inode
        .adopt_private_writer(writer.try_clone().unwrap().into_private_fd())
        .unwrap();
    drop(writer);
    busy(inode.admission().unwrap().deny_writers());
    drop(alias);
    let denial = inode.admission().unwrap().deny_writers().unwrap();
    assert!(
        inode
            .adopt_private_writer(duplicate(denial.descriptor()).unwrap())
            .is_err()
    );
    busy(inode.admission().unwrap().writer());
    drop(denial);
    let writer = inode.admission().unwrap().writer().unwrap();
    fs::remove_file(locator).unwrap();
    drop(server);
    assert_eq!(
        writer.check_live().unwrap_err().raw_os_error(),
        Some(libc::EIO)
    );
    assert!(inode.admission().unwrap().writer().is_err());
    assert!(!fs::read_dir(inode.directory()).unwrap().any(|e| {
        e.unwrap()
            .path()
            .extension()
            .is_some_and(|s| s == "writers")
    }));
    println!("{MARKER}");
}
#[test]
fn actual_identity_round_trip_rejects_invalid_fields_and_aliases_keep_lock() {
    const MARKER: &str = "INODE_ALIAS_FINAL_CLOSE_FIXTURE_EXECUTED";
    if isolated_fork_fixture(
        "inode_lease::tests::actual_identity_round_trip_rejects_invalid_fields_and_aliases_keep_lock",
        MARKER,
    ) {
        return;
    }
    let fixture = Fixture::new();
    let directory = File::open(&fixture.path).unwrap();
    assert_eq!(
        Inode::open(fixture.inode.directory(), directory.as_fd())
            .err()
            .unwrap()
            .raw_os_error(),
        Some(libc::EINVAL)
    );
    let socket =
        unsafe { OwnedFd::from_raw_fd(libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0)) };
    assert_eq!(
        Inode::open(fixture.inode.directory(), socket.as_fd())
            .err()
            .unwrap()
            .raw_os_error(),
        Some(libc::EINVAL)
    );
    let identity = Identity::from_fd(fixture.file.as_fd()).unwrap();
    assert_eq!(identity, fixture.inode.identity());
    assert_eq!(
        Identity::from_bytes(&identity.to_bytes()).unwrap(),
        identity
    );
    let mut synthetic = identity;
    synthetic.dev = u32::MAX as u64;
    assert_eq!(
        Identity::from_bytes(&synthetic.to_bytes()).unwrap().dev,
        (-1i32 as u32) as u64
    );
    synthetic.dev = u32::MAX as u64 + 1;
    assert!(Identity::from_bytes(&synthetic.to_bytes()).is_err());
    synthetic = identity;
    synthetic.birth_nanoseconds = 1_000_000_000;
    assert!(Identity::from_bytes(&synthetic.to_bytes()).is_err());
    let writer = fixture.inode.admission().unwrap().writer().unwrap();
    let alias = writer.try_clone().unwrap();
    drop(writer);
    busy(fixture.inode.admission().unwrap().exclusive());
    let carrier = alias.into_private_fd();
    let writer = fixture.inode.adopt_private_writer(carrier).unwrap();
    busy(fixture.inode.admission().unwrap().exclusive());
    drop(writer);
    assert!(fixture.inode.admission().unwrap().exclusive().is_ok());
    assert!(
        fixture
            .inode
            .adopt_private_writer(duplicate(fixture.file.as_fd()).unwrap())
            .is_err()
    );
    println!("{MARKER}");
}
#[test]
fn exclusive_enable_build_never_blocks_a_writer_holding_admission() {
    const MARKER: &str = "INODE_EXCLUSIVE_FINAL_ALIAS_FIXTURE_EXECUTED";
    if isolated_fork_fixture(
        "inode_lease::tests::exclusive_enable_build_never_blocks_a_writer_holding_admission",
        MARKER,
    ) {
        return;
    }
    let fixture = Fixture::new();
    let admission = fixture.inode.admission().unwrap();
    let exclusive = admission.exclusive().unwrap();
    let slot = admission.enable_slot().unwrap();
    drop(admission);
    let admission = fixture.inode.admission().unwrap();
    assert_eq!(
        admission.writer().err().unwrap().raw_os_error(),
        Some(libc::EBUSY)
    );
    busy(admission.enable_slot());
    drop(admission);
    let reacquired = fixture.inode.admission().unwrap();
    drop(reacquired);
    drop(slot);
    drop(exclusive);
    assert!(fixture.inode.admission().unwrap().writer().is_ok());
    println!("{MARKER}");
}
fn byte(fd: i32, value: u8) {
    assert_eq!(
        unsafe { libc::write(fd, (&value as *const u8).cast(), 1) },
        1
    );
}
fn read_byte(fd: i32) -> u8 {
    let mut event = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(
        unsafe { libc::poll(&mut event, 1, 2000) },
        1,
        "owned child did not produce a receipt"
    );
    let mut value = 0;
    assert_eq!(
        unsafe { libc::read(fd, (&mut value as *mut u8).cast(), 1) },
        1
    );
    value
}
fn pipe() -> [OwnedFd; 2] {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    unsafe { [OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])] }
}
#[test]
fn readonly_enablers_share_writer_denial_but_not_enable_slot() {
    const MARKER: &str = "INODE_READONLY_FINAL_ALIAS_FIXTURE_EXECUTED";
    if isolated_fork_fixture(
        "inode_lease::tests::readonly_enablers_share_writer_denial_but_not_enable_slot",
        MARKER,
    ) {
        return;
    }
    let fixture = Fixture::new();
    let admission = fixture.inode.admission().unwrap();
    let first = admission.deny_writers().unwrap();
    let slot = admission.enable_slot().unwrap();
    drop(admission);
    let admission = fixture.inode.admission().unwrap();
    let second = admission.deny_writers().unwrap();
    busy(admission.enable_slot());
    assert_eq!(
        admission.writer().err().unwrap().raw_os_error(),
        Some(libc::EBUSY)
    );
    drop(admission);
    let alias = second.try_clone().unwrap();
    drop(first);
    drop(second);
    drop(slot);
    assert_eq!(
        fixture
            .inode
            .admission()
            .unwrap()
            .writer()
            .err()
            .unwrap()
            .raw_os_error(),
        Some(libc::EBUSY)
    );
    drop(alias);
    let writer = fixture.inode.admission().unwrap().writer().unwrap();
    busy(fixture.inode.admission().unwrap().deny_writers());
    drop(writer);
    assert!(fixture.inode.admission().unwrap().deny_writers().is_ok());
    println!("{MARKER}");
}
#[test]
fn actual_child_exit_and_crash_release_writer_only_on_final_close() {
    const MARKER: &str = "INODE_WRITER_FORK_FIXTURE_EXECUTED";
    if isolated_fork_fixture(
        "inode_lease::tests::actual_child_exit_and_crash_release_writer_only_on_final_close",
        MARKER,
    ) {
        return;
    }
    for crash in [false, true] {
        let fixture = Fixture::new();
        let ready = pipe();
        let exit = pipe();
        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child == 0 {
            let writer = match fixture
                .inode
                .admission()
                .and_then(|admission| admission.writer())
            {
                Ok(writer) => writer,
                Err(_) => unsafe { libc::_exit(31) },
            };
            let alias = match writer.try_clone() {
                Ok(alias) => alias,
                Err(_) => unsafe { libc::_exit(32) },
            };
            drop(writer);
            unsafe {
                libc::write(ready[1].as_raw_fd(), b"r".as_ptr().cast(), 1);
            }
            let mut command = 0u8;
            unsafe {
                libc::read(exit[0].as_raw_fd(), (&mut command as *mut u8).cast(), 1);
            }
            let _live = alias;
            unsafe { libc::_exit(0) }
        }
        let mut owned_child = OwnedChild(Some(child));
        assert_eq!(read_byte(ready[0].as_raw_fd()), b'r');
        busy(fixture.inode.admission().unwrap().exclusive());
        if crash {
            assert_eq!(unsafe { libc::kill(child, libc::SIGKILL) }, 0);
        } else {
            byte(exit[1].as_raw_fd(), b'e');
        }
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        owned_child.0 = None;
        if crash {
            assert!(libc::WIFSIGNALED(status));
            assert_eq!(libc::WTERMSIG(status), libc::SIGKILL);
        } else {
            assert!(libc::WIFEXITED(status));
            assert_eq!(libc::WEXITSTATUS(status), 0);
        }
        assert!(fixture.inode.admission().unwrap().exclusive().is_ok());
    }
    println!("{MARKER}");
}
#[test]
fn scm_carrier_keeps_actual_open_description_after_sender_close() {
    const MARKER: &str = "INODE_SCM_LIFETIME_FIXTURE_EXECUTED";
    if isolated_fork_fixture(
        "inode_lease::tests::scm_carrier_keeps_actual_open_description_after_sender_close",
        MARKER,
    ) {
        return;
    }
    let fixture = Fixture::new();
    let writer = fixture.inode.admission().unwrap().writer().unwrap();
    let mut sockets = [0; 2];
    assert_eq!(
        unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sockets.as_mut_ptr()) },
        0
    );
    let sender = unsafe { OwnedFd::from_raw_fd(sockets[0]) };
    let receiver = unsafe { OwnedFd::from_raw_fd(sockets[1]) };
    let mut value = 1u8;
    let mut iov = libc::iovec {
        iov_base: (&mut value as *mut u8).cast(),
        iov_len: 1,
    };
    let size = unsafe { libc::CMSG_SPACE(4) } as usize;
    let mut control = vec![0u8; size];
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = size as _;
    let header = unsafe { libc::CMSG_FIRSTHDR(&message) };
    unsafe {
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(4);
        (libc::CMSG_DATA(header) as *mut i32).write_unaligned(writer.descriptor().as_raw_fd());
    }
    assert_eq!(unsafe { libc::sendmsg(sender.as_raw_fd(), &message, 0) }, 1);
    drop(writer);
    busy(fixture.inode.admission().unwrap().exclusive());
    control.fill(0);
    message.msg_controllen = size as _;
    assert_eq!(
        unsafe { libc::recvmsg(receiver.as_raw_fd(), &mut message, 0) },
        1
    );
    let fd = unsafe {
        (libc::CMSG_DATA(libc::CMSG_FIRSTHDR(&message)) as *const i32).read_unaligned()
    };
    let lease = fixture
        .inode
        .adopt_writer(unsafe { OwnedFd::from_raw_fd(fd) })
        .unwrap();
    busy(fixture.inode.admission().unwrap().exclusive());
    drop(lease);
    assert!(fixture.inode.admission().unwrap().exclusive().is_ok());
    println!("{MARKER}");
}
#[test]
fn lease_access_matches_the_lock_type() {
    const MARKER: &str = "INODE_LEASE_ACCESS_FIXTURE_EXECUTED";
    if isolated_fork_fixture(
        "inode_lease::tests::lease_access_matches_the_lock_type",
        MARKER,
    ) {
        return;
    }
    fn access(fd: &PrivateFd) -> i32 {
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        flags & libc::O_ACCMODE
    }
    let fixture = Fixture::new();
    let inode = &fixture.inode;
    let admission = inode.admission().unwrap();
    let writer = admission.writer().unwrap();
    assert_eq!(access(&writer.descriptor), libc::O_RDONLY);
    busy(admission.deny_writers());
    drop(writer);
    let denial = admission.deny_writers().unwrap();
    assert_eq!(access(&denial.descriptor), libc::O_RDONLY);
    assert_eq!(
        admission.writer().err().unwrap().raw_os_error(),
        Some(libc::EBUSY)
    );
    drop(denial);
    assert_eq!(
        access(&admission.exclusive().unwrap().descriptor),
        libc::O_WRONLY
    );
    println!("{MARKER}");
}
#[test]
fn a_denial_cannot_be_adopted_as_its_own_writer() {
    const MARKER: &str = "INODE_DENIAL_ADOPTION_FIXTURE_EXECUTED";
    if isolated_fork_fixture(
        "inode_lease::tests::a_denial_cannot_be_adopted_as_its_own_writer",
        MARKER,
    ) {
        return;
    }
    let fixture = Fixture::new();
    let inode = &fixture.inode;
    let denial = inode.admission().unwrap().deny_writers().unwrap();
    let alias = denial.descriptor.try_clone().unwrap();
    assert_eq!(
        unsafe { libc::lseek(alias.as_raw_fd(), inode.slot(), libc::SEEK_SET) },
        inode.slot()
    );
    busy(inode.adopt_private_writer(alias));
    busy(inode.admission().unwrap().writer());
    drop(denial);
    assert!(inode.admission().unwrap().writer().is_ok());
    println!("{MARKER}");
}

#[test]
fn only_the_writer_carrier_needs_a_slot_in_its_position() {
    let fixture = Fixture::new();
    let inode = &fixture.inode;
    let _lock = inode.offset_lock().unwrap();
    assert!(
        !inode
            .directory()
            .join(format!("{:x}.offset", inode.identity().dev))
            .exists()
    );

    let writer = inode
        .admission()
        .unwrap()
        .writer()
        .unwrap()
        .into_fd()
        .unwrap();
    let fd = writer.as_raw_fd();
    assert_eq!(unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) }, inode.slot());
    let wrong = inode.slot() ^ 1;
    assert_eq!(unsafe { libc::lseek(fd, wrong, libc::SEEK_SET) }, wrong);
    assert_eq!(
        inode.adopt_writer(writer).err().unwrap().raw_os_error(),
        Some(libc::EINVAL)
    );
}
#[test]
fn offset_lock_parallel_readers_open_same_node_and_preserve_shared_position() {
    use std::io::{Read, Seek, Write};
    for precreated in [false, true] {
        let mut fixture = Fixture::new();
        let bytes = (0u64..128).flat_map(u64::to_le_bytes).collect::<Vec<_>>();
        fixture.file.write_all(&bytes).unwrap();
        fixture.file.rewind().unwrap();
        if precreated {
            drop(fixture.inode.offset_lock().unwrap());
        }
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut workers = Vec::new();
        for _ in 0..4 {
            let inode = fixture.inode.clone();
            let mut source = fixture.file.try_clone().unwrap();
            let barrier = barrier.clone();
            workers.push(std::thread::spawn(move || -> io::Result<Vec<u64>> {
                barrier.wait();
                let mut values = Vec::new();
                loop {
                    let _lock = inode.offset_lock()?;
                    let mut bytes = [0u8; 8];
                    let count = source.read(&mut bytes)?;
                    if count == 0 {
                        break;
                    }
                    if count != 8 {
                        return Err(io::Error::from_raw_os_error(libc::EIO));
                    }
                    values.push(u64::from_le_bytes(bytes));
                }
                Ok(values)
            }));
        }
        let results = workers
            .into_iter()
            .map(|worker| worker.join())
            .collect::<Vec<_>>();
        let mut values = Vec::new();
        for result in results {
            values.extend(result.unwrap().unwrap());
        }
        values.sort_unstable();
        assert_eq!(
            values,
            (0u64..128).collect::<Vec<_>>(),
            "precreated={precreated}"
        );
    }
}
#[test]
fn offset_lock_serializes_processes() {
    const MARKER: &str = "INODE_OFFSET_FORK_FIXTURE_EXECUTED";
    if isolated_fork_fixture(
        "inode_lease::tests::offset_lock_serializes_processes",
        MARKER,
    ) {
        return;
    }
    let fixture = Fixture::new();
    let lock = fixture.inode.offset_lock().unwrap();
    let ready = pipe();
    let acquired = pipe();
    let child = unsafe { libc::fork() };
    assert!(child >= 0);
    if child == 0 {
        // The child's own handle of the inode, as a fork child restores
        // its open files; the parent's handle and lock stay its own.
        std::mem::forget(lock);
        let inode = match Inode::open(fixture.inode.directory(), fixture.file.as_fd()) {
            Ok(inode) => inode,
            Err(_) => unsafe { libc::_exit(40) },
        };
        byte(ready[1].as_raw_fd(), b'r');
        let _lock = match inode.offset_lock() {
            Ok(lock) => lock,
            Err(_) => unsafe { libc::_exit(41) },
        };
        byte(acquired[1].as_raw_fd(), b'a');
        unsafe { libc::_exit(0) }
    }
    let mut owned_child = OwnedChild(Some(child));
    assert_eq!(read_byte(ready[0].as_raw_fd()), b'r');
    let mut event = libc::pollfd {
        fd: acquired[0].as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut event, 1, 100) }, 0);
    drop(lock);
    assert_eq!(unsafe { libc::poll(&mut event, 1, 2000) }, 1);
    assert_eq!(read_byte(acquired[0].as_raw_fd()), b'a');
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    owned_child.0 = None;
    assert!(libc::WIFEXITED(status));
    assert_eq!(libc::WEXITSTATUS(status), 0);
    assert!(fixture.inode.offset_lock().is_ok());
    println!("{MARKER}");
}
/// Handles share one open lease directory while its path names it, and
/// open the directory that replaced it once it does not.
#[test]
fn inodes_share_their_lease_directory_while_its_path_names_it() {
    let fixture = Fixture::new();
    let locks = fixture.path.join("locks");
    let other = Inode::open(&locks, fixture.file.as_fd()).unwrap();
    assert!(Arc::ptr_eq(&fixture.inode.0.directory, &other.0.directory));
    fs::rename(&locks, fixture.path.join("replaced")).unwrap();
    fs::create_dir(&locks).unwrap();
    let replacement = Inode::open(&locks, fixture.file.as_fd()).unwrap();
    assert!(!Arc::ptr_eq(
        &fixture.inode.0.directory,
        &replacement.0.directory
    ));
    let admission = replacement.admission().unwrap();
    let enable = admission.enable_slot().unwrap();
    let offset = replacement.offset_lock().unwrap();
    assert!(fs::read_dir(&locks).unwrap().next().is_none());
    drop((offset, admission));
    busy(replacement.admission().unwrap().enable_slot());
    drop(enable);
    assert!(replacement.admission().unwrap().enable_slot().is_ok());
}
/// Inodes of one device share its lock files but not their locks: a
/// reused inode number is another identity, and a writer carrier of
/// one inode is no carrier of another.
#[test]
fn inodes_of_a_device_lock_their_own_slots() {
    let fixture = Fixture::new();
    let other = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(fixture.path.join("other"))
        .unwrap();
    let other = Inode::open(fixture.inode.directory(), other.as_fd()).unwrap();
    let writer = fixture.inode.admission().unwrap().writer().unwrap();
    let exclusive = other.admission().unwrap().exclusive().unwrap();
    busy(fixture.inode.admission().unwrap().exclusive());
    assert_eq!(
        other
            .admission()
            .unwrap()
            .writer()
            .err()
            .unwrap()
            .raw_os_error(),
        Some(libc::EBUSY)
    );
    assert_eq!(
        other
            .adopt_private_writer(writer.try_clone().unwrap().into_private_fd())
            .err()
            .unwrap()
            .raw_os_error(),
        Some(libc::EINVAL)
    );
    drop((writer, exclusive));
    let mut reused = fixture.inode.identity();
    reused.birth_nanoseconds = (reused.birth_nanoseconds + 1) % 1_000_000_000;
    assert_ne!(reused.slot(), fixture.inode.identity().slot());
    let mut names = fs::read_dir(fixture.inode.directory())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    names.sort();
    let dev = fixture.inode.identity().dev;
    let expected = ["writers"].map(|kind| format!("{dev:x}.{kind}"));
    assert_eq!(names, expected);
}
#[test]
fn canonical_directory_and_lock_nodes_reject_symlink_redirection() {
    let fixture = Fixture::new();
    let alias = fixture.path.join("alias");
    std::os::unix::fs::symlink(fixture.inode.directory(), &alias).unwrap();
    assert_eq!(
        Inode::open(&alias, fixture.file.as_fd())
            .err()
            .unwrap()
            .raw_os_error(),
        Some(libc::ELOOP)
    );
    let target = fixture
        .inode
        .directory()
        .join(format!("{:x}.writers", fixture.inode.identity().dev));
    std::os::unix::fs::symlink(fixture.path.join("source"), &target).unwrap();
    assert!(fixture.inode.admission().unwrap().writer().is_err());
}
