use super::*;

fn native_owner_fixture() -> aim_storage::pty_owner::transport::RunningServer {
    use std::os::unix::fs::DirBuilderExt;
    let runtime = crate::vfs::runtime_dir().unwrap();
    let pairs = runtime.join("pty-fixture-pairs");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&pairs)
        .unwrap();
    let pairs = std::fs::canonicalize(pairs).unwrap();
    let table =
        crate::sys::cred::publish_current_for_owner(&runtime.join("identity/by-pid")).unwrap();
    let name = format!("dev.aim.pty-fixture.{}", std::process::id());
    let owner = aim_storage::pty_owner::transport::RunningServer::start_with_credentials(
        &name, &pairs, &table,
    )
    .unwrap();
    owner
        .config
        .write(&runtime.join("pty-control-owner"))
        .unwrap();
    owner
}
struct GuestFd(i32);
impl std::os::fd::AsRawFd for GuestFd {
    fn as_raw_fd(&self) -> i32 {
        self.0
    }
}
impl Drop for GuestFd {
    fn drop(&mut self) {
        crate::sys::fdtab::close_owned_guest(self.0, false).unwrap();
    }
}
#[test]
fn devpts_names_are_decimal_indices() {
    assert_eq!(pts_index("/dev/pts/0"), Some(0));
    assert_eq!(pts_index("/dev/pts/1234"), Some(1234));
    for name in [
        "/dev/pts/x",
        "/dev/pts/",
        "/dev/pts/07",
        "/dev/pts/+7",
        "/dev/ptmx",
    ] {
        assert_eq!(pts_index(name), None, "{name}");
    }
    assert_eq!(host_index("/dev/ttys007"), Some(7));
    assert_eq!(host_index("/dev/ttyp0"), None);
}

/// #2112: the Mac's own terminals are no guest devpts node. A Darwin
/// pty made outside the guest (as a Terminal window's is) cannot be
/// opened by its number, and its slave has no guest name.
#[test]
fn host_terminals_have_no_guest_devpts_name() {
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::tty::tests::host_terminals_have_no_guest_devpts_name",
    ) {
        return;
    }
    use std::ffi::CString;
    let (_guard, root) = crate::vfs::test_view();
    let _owner = native_owner_fixture();
    let device = root.join("host-tty-dev");
    std::fs::create_dir_all(device.join("pts")).unwrap();
    crate::vfs::add_mount(
        "/dev",
        device.clone(),
        crate::vfs::Area::Writable,
        "host-tty-dev",
        "tmpfs",
    )
    .unwrap();
    // SAFETY: a host pty pair made and closed here.
    unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(master >= 0);
        assert_eq!(libc::grantpt(master), 0);
        assert_eq!(libc::unlockpt(master), 0);
        let mut name = [0 as libc::c_char; 128];
        assert_eq!(
            libc::ioctl(master, DARWIN_TIOCPTYGNAME, name.as_mut_ptr()),
            0
        );
        let host = std::ffi::CStr::from_ptr(name.as_ptr())
            .to_str()
            .unwrap()
            .to_owned();
        let number = host_index(&host).unwrap();
        let guest = CString::new(format!("/dev/pts/{number}")).unwrap();
        let opened = crate::sys::fs::openat([
            crate::vfs::LINUX_AT_FDCWD as u64,
            guest.as_ptr() as u64,
            2 | 0x100,
            0,
            0,
            0,
        ]);
        assert_eq!(opened, -(crate::errno::ENOENT as i64));
        assert!(crate::sys::attrs::path_stat(guest.to_str().unwrap()).is_err());
        assert_eq!(pts_guest(&host), None);
        libc::close(master);
    }
    assert!(crate::vfs::remove_mount("/dev").unwrap());
    std::fs::remove_dir_all(device).unwrap();
}

#[test]
fn termios_round_trips_through_linux() {
    // SAFETY: plain struct.
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    t.c_iflag = libc::ICRNL | libc::IXON | libc::IUTF8;
    t.c_oflag = libc::OPOST | libc::ONLCR;
    t.c_cflag = libc::CS8 | libc::CREAD | libc::HUPCL;
    t.c_lflag = libc::ISIG | libc::ICANON | libc::ECHO | libc::ECHOE | libc::IEXTEN;
    t.c_ispeed = 38400;
    t.c_ospeed = 38400;
    t.c_cc[libc::VINTR] = 3;
    t.c_cc[libc::VMIN] = 1;
    let linux = to_linux(&t);
    let word = |i: usize| u32::from_ne_bytes(linux[i * 4..i * 4 + 4].try_into().unwrap());
    // Linux's values (asm-generic/termbits.h).
    assert_eq!(word(0), 0o400 | 0o2000 | 0o40000);
    assert_eq!(word(1), 0o1 | 0o4);
    assert_eq!(word(2), 0o60 | 0o200 | 0o2000 | 0o17);
    assert_eq!(word(3), 0o1 | 0o2 | 0o10 | 0o20 | 0o100000);
    assert_eq!(linux[17], 3);
    assert_eq!(linux[17 + 6], 1);
    // SAFETY: plain struct.
    let mut back: libc::termios = unsafe { std::mem::zeroed() };
    from_linux(&linux, &mut back);
    assert_eq!(
        (back.c_iflag, back.c_oflag, back.c_cflag, back.c_lflag),
        (t.c_iflag, t.c_oflag, t.c_cflag, t.c_lflag)
    );
    assert_eq!(back.c_ospeed, 38400);
    assert_eq!(back.c_cc[libc::VINTR], 3);
}

#[test]
fn pty_allocator_filesystem_identity_survives_unlock_and_reuse_without_foreign_grants() {
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::tty::tests::pty_allocator_filesystem_identity_survives_unlock_and_reuse_without_foreign_grants",
    ) {
        return;
    }
    use crate::sys::{attrs, fs, fsops};
    use std::{ffi::CString, os::fd::AsRawFd};
    let (_guard, root) = crate::vfs::test_view();
    let _owner = native_owner_fixture();
    let device = root.join("shell-pty-device");
    std::fs::create_dir_all(device.join("pts")).unwrap();
    crate::vfs::add_mount(
        "/dev",
        device.clone(),
        crate::vfs::Area::Writable,
        "shell-pty-device",
        "tmpfs",
    )
    .unwrap();
    let mut shell = crate::sys::cred::current();
    shell.uid = [2000; 4];
    shell.gid = [2000; 4];
    shell.groups.clear();
    shell.cap_eff = 0;
    shell.cap_perm = 0;
    let mut foreign = shell.clone();
    foreign.uid = [2001; 4];
    foreign.gid = [2001; 4];
    let allocate = |identity: &crate::sys::cred::Identity| unsafe {
        let fd = fs::openat_as(
            [
                crate::vfs::LINUX_AT_FDCWD as u64,
                c"/dev/ptmx".as_ptr() as u64,
                2 | 0x100,
                0,
                0,
                0,
            ],
            identity,
        );
        assert!(fd >= 0, "PTY allocation: {fd}");
        let master = GuestFd(fd as i32);
        let mut number = u32::MAX;
        assert_eq!(
            ioctl(master.as_raw_fd(), TIOCGPTN, &mut number as *mut u32 as u64),
            Some(0)
        );
        (master, number)
    };
    let unlock = |master: &GuestFd| {
        let mut value = 0i32;
        assert_eq!(
            ioctl(
                master.as_raw_fd(),
                TIOCSPTLCK,
                &mut value as *mut i32 as u64
            ),
            Some(0)
        );
    };
    let open = |path: &CString, identity: &crate::sys::cred::Identity| {
        fs::openat_as(
            [
                crate::vfs::LINUX_AT_FDCWD as u64,
                path.as_ptr() as u64,
                2 | 0x100,
                0,
                0,
                0,
            ],
            identity,
        )
    };
    let (master, number) = allocate(&shell);
    let path = CString::new(format!("/dev/pts/{number}")).unwrap();
    let stat = attrs::path_stat(path.to_str().unwrap()).unwrap();
    assert_eq!(
        (stat.st_uid, stat.st_gid, stat.st_mode & 0o777),
        (2000, 2000, 0o600)
    );
    let path_fd = fs::openat_as(
        [
            crate::vfs::LINUX_AT_FDCWD as u64,
            path.as_ptr() as u64,
            fs::O_PATH,
            0,
            0,
            0,
        ],
        &shell,
    ) as i32;
    assert!(path_fd >= 0);
    // The only host descriptor of the O_PATH description is a directory;
    // even Darwin O_EVTONLY on the slave would invoke its device open.
    let mut backing: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(path_fd, &mut backing) }, 0);
    assert_eq!(backing.st_mode & libc::S_IFMT, libc::S_IFDIR);
    let reference = super::super::fdtab::character_reference(path_fd).unwrap();
    assert_eq!(reference.stat(path_fd).unwrap().st_ino, stat.st_ino);
    assert_eq!(fs::stat_fd_kernel(path_fd).unwrap().st_uid, 2000);
    assert_eq!(open(&path, &foreign), -(crate::errno::EACCES as i64));
    assert_eq!(open(&path, &shell), -(crate::errno::EIO as i64));
    unlock(&master);
    assert_eq!(
        fsops::fchmodat([
            crate::vfs::LINUX_AT_FDCWD as u64,
            path.as_ptr() as u64,
            0o640,
            0,
            0,
            0
        ]),
        0
    );
    assert_eq!(
        fsops::fchownat([
            crate::vfs::LINUX_AT_FDCWD as u64,
            path.as_ptr() as u64,
            2000,
            2020,
            0,
            0
        ]),
        0
    );
    // Physical backend grant operations may alter ctime. Guest ownership
    // is bound to the immutable allocation inode/generation, not ctime.
    assert_eq!(unsafe { libc::grantpt(master.as_raw_fd()) }, 0);
    assert_eq!(unsafe { libc::grantpt(master.as_raw_fd()) }, 0);
    unlock(&master);
    let changed = attrs::path_stat(path.to_str().unwrap()).unwrap();
    assert_eq!(
        (changed.st_uid, changed.st_gid, changed.st_mode & 0o777),
        (2000, 2020, 0o640)
    );
    assert_eq!(open(&path, &foreign), -(crate::errno::EACCES as i64));
    let slave = open(&path, &shell);
    assert!(slave >= 0);
    assert_eq!(fs::close([slave as u64, 0, 0, 0, 0, 0]), 0);
    drop(master);
    let mut held = Vec::new();
    let mut reused = None;
    // devpts hands the lowest free index out: the freed one once the
    // owner has released its pair, and a later one while it has not
    // yet (those are held so they stay in use).
    for _ in 0..64 {
        let allocation = allocate(&foreign);
        if allocation.1 == number {
            reused = Some(allocation.0);
            break;
        }
        held.push(allocation.0);
    }
    let master = reused.expect("freed owned slave not found within allocation bound");
    unlock(&master);
    let fresh = attrs::path_stat(path.to_str().unwrap()).unwrap();
    assert_ne!((fresh.st_dev, fresh.st_ino), (stat.st_dev, stat.st_ino));
    assert!(reference.stat(path_fd).is_err());
    assert!(fs::stat_fd_kernel(path_fd).is_err());
    assert_eq!(fs::close([path_fd as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(
        (fresh.st_uid, fresh.st_gid, fresh.st_mode & 0o777),
        (2001, 2001, 0o600)
    );
    assert_eq!(open(&path, &shell), -(crate::errno::EACCES as i64));
    let slave = open(&path, &foreign);
    assert!(slave >= 0);
    assert_eq!(fs::close([slave as u64, 0, 0, 0, 0, 0]), 0);
    drop(master);
    drop(held);
    // A durable metadata failure must fail allocation and close its new
    // master, rather than report an unowned successful terminal.
    attrs::FAIL_ATTRS.with(|fail| fail.set(true));
    let failed = fs::openat_as(
        [
            crate::vfs::LINUX_AT_FDCWD as u64,
            c"/dev/ptmx".as_ptr() as u64,
            2 | 0x100,
            0,
            0,
            0,
        ],
        &shell,
    );
    assert_eq!(failed, -(crate::errno::ENOSPC as i64));
    assert!(crate::vfs::remove_mount("/dev").unwrap());
    std::fs::remove_dir_all(device).unwrap();
}

#[test]
fn pty_slave_open_obeys_real_guest_namespace_ancestors_and_exec_import() {
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::tty::tests::pty_slave_open_obeys_real_guest_namespace_ancestors_and_exec_import",
    ) {
        return;
    }
    use std::ffi::CString;
    let (_guard, root) = crate::vfs::test_view();
    let _owner = native_owner_fixture();
    let device = root.join("owned-pty-dev");
    std::fs::create_dir_all(&device).unwrap();
    crate::vfs::add_mount(
        "/dev",
        device.clone(),
        crate::vfs::Area::Writable,
        "owned-pty-dev",
        "tmpfs",
    )
    .unwrap();
    unsafe {
        let master = crate::sys::fs::openat([
            crate::vfs::LINUX_AT_FDCWD as u64,
            c"/dev/ptmx".as_ptr() as u64,
            2 | 0x100,
            0,
            0,
            0,
        ]);
        assert!(master >= 0, "PTY allocation: {master}");
        let master = GuestFd(master as i32);
        use std::os::fd::AsRawFd;
        let mut unlock = 0i32;
        assert_eq!(
            ioctl(
                master.as_raw_fd(),
                TIOCSPTLCK,
                &mut unlock as *mut i32 as u64
            ),
            Some(0)
        );
        let mut number = u32::MAX;
        assert_eq!(
            ioctl(master.as_raw_fd(), TIOCGPTN, &mut number as *mut u32 as u64),
            Some(0)
        );
        // The guest's first pair.
        assert_eq!(number, 0);
        let slave = CString::new(format!("/dev/pts/{number}")).unwrap();
        let open = || {
            crate::sys::fs::openat([
                crate::vfs::LINUX_AT_FDCWD as u64,
                slave.as_ptr() as u64,
                2 | 0x100,
                0,
                0,
                0,
            ])
        };
        // A real master does not make a missing guest ancestor searchable.
        assert_eq!(open(), -(crate::errno::ENOENT as i64));
        std::fs::create_dir(device.join("pts")).unwrap();
        for imported in [false, true] {
            if imported {
                let mounts = crate::vfs::own_mounts_text();
                crate::vfs::load_own_mounts(&mounts).unwrap();
            }
            let fd = open();
            assert!(fd >= 0, "PTY slave open after import={imported}: {fd}");
            let mut size: libc::winsize = std::mem::zeroed();
            assert_eq!(libc::ioctl(fd as i32, libc::TIOCGWINSZ, &mut size), 0);
            assert_eq!(crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        }
        drop(master);
    }
    assert!(crate::vfs::remove_mount("/dev").unwrap());
    // Importing the same live namespace retains its one mount object.
    assert!(!crate::vfs::remove_mount("/dev").unwrap());
    std::fs::remove_dir_all(device).unwrap();
}

#[test]
fn a_pty_pair_through_the_ioctls() {
    // SAFETY: a host pty pair made and closed here.
    unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(master >= 0);
        let mut unlock = 0i32;
        assert_eq!(
            ioctl(master, TIOCSPTLCK, &mut unlock as *mut i32 as u64),
            Some(0)
        );
        // A Darwin master the guest's owner does not hold: its index is
        // its own instance's, the Darwin slave number.
        let mut n = u32::MAX;
        assert_eq!(ioctl(master, TIOCGPTN, &mut n as *mut u32 as u64), Some(0));
        let host = format!("/dev/ttys{n:03}");
        let slave = libc::open(
            std::ffi::CString::new(host).unwrap().as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY,
        );
        assert!(slave >= 0);
        // cfmakeraw, as adbd makes a raw pty, through Linux's termios.
        let mut linux = [0u8; LINUX_TERMIOS];
        assert_eq!(ioctl(slave, TCGETS, linux.as_mut_ptr() as u64), Some(0));
        let lflag = u32::from_ne_bytes(linux[12..16].try_into().unwrap());
        linux[12..16].copy_from_slice(&(lflag & !(0o2 | 0o10 | 0o1 | 0o100000)).to_ne_bytes());
        let oflag = u32::from_ne_bytes(linux[4..8].try_into().unwrap());
        linux[4..8].copy_from_slice(&(oflag & !0o1).to_ne_bytes());
        assert_eq!(ioctl(slave, TCSETSW, linux.as_ptr() as u64), Some(0));
        let mut t: libc::termios = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(slave, &mut t), 0);
        assert_eq!(t.c_lflag & (libc::ICANON | libc::ECHO), 0);
        // Raw: a newline goes through as is.
        assert_eq!(libc::write(slave, b"a\nb".as_ptr().cast(), 3), 3);
        let mut buf = [0u8; 8];
        let got = libc::read(master, buf.as_mut_ptr().cast(), buf.len());
        assert_eq!(&buf[..got as usize], b"a\nb");
        // Not a terminal.
        let mut fds = [0; 2];
        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
        assert_eq!(
            ioctl(fds[0], TCGETS, linux.as_mut_ptr() as u64),
            Some(-(ENOTTY as i64))
        );
        for fd in [slave, master, fds[0], fds[1]] {
            libc::close(fd);
        }
    }
}
