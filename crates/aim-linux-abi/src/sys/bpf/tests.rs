use super::*;

/// The shared view names the runtime directory, which holds the objects:
/// made by another test meanwhile, it would move them.
fn objects_stay() {
    drop(vfs::test_view());
}

#[test]
fn returned_objects_are_guest_owned_cloexec_and_reopened_with_fresh_visibility() {
    if fdtab::isolated_kernel_test(
        "sys::bpf::tests::returned_objects_are_guest_owned_cloexec_and_reopened_with_fresh_visibility",
    ) {
        return;
    }
    crate::diag::install_signal_handlers();
    let (_view, root) = vfs::test_view();
    std::fs::create_dir_all(root.join("data/bpffs")).unwrap();
    vfs::add_mount(
        "/sys/fs/bpf",
        root.join("data/bpffs"),
        vfs::Area::Writable,
        "bpf",
        "bpf",
    )
    .unwrap();
    let pin = root.join("data/bpffs/publication-pin");
    let guest = std::ffi::CString::new("/sys/fs/bpf/publication-pin").unwrap();
    let mut map = [0u32; 24];
    map[..5].copy_from_slice(&[ARRAY, 4, 8, 2, 0]);
    let mut prog = [0u32; 24];
    prog[0] = 1;
    prog[1] = 1;
    let btf = [0x9fu8, 0xeb, 1, 0, 24, 0, 0, 0];
    let mut btf_attr = [0u32; 24];
    btf_attr[..2].copy_from_slice(&ptr(btf.as_ptr()));
    btf_attr[4] = btf.len() as u32;
    for (cmd, attr) in [
        (MAP_CREATE, &mut map),
        (PROG_LOAD, &mut prog),
        (BTF_LOAD, &mut btf_attr),
    ] {
        let fd = call(cmd, attr);
        assert!(fd >= 0, "command {cmd} returned {fd}");
        assert!(fdtab::visible(fd as i32));
        assert_eq!(
            super::super::fs::fcntl([fd as u64, 1, 0, 0, 0, 0]),
            libc::FD_CLOEXEC as i64
        );
        let mut before = [0u64; 16];
        assert_eq!(
            super::super::fs::fstat([fd as u64, before.as_mut_ptr() as u64, 0, 0, 0, 0]),
            0
        );
        let mut info = [0u8; 96];
        let mut info_attr = [0u32; 24];
        info_attr[0] = fd as u32;
        info_attr[1] = 96;
        info_attr[2..4].copy_from_slice(&ptr(info.as_mut_ptr()));
        assert_eq!(call(OBJ_GET_INFO_BY_FD, &mut info_attr), 0);
        info_attr[2..4].copy_from_slice(&ptr(1usize as *const u8));
        assert_eq!(call(OBJ_GET_INFO_BY_FD, &mut info_attr), -(EFAULT as i64));
        info_attr[2..4].copy_from_slice(&ptr(info.as_mut_ptr()));
        let held = fdtab::pin_guest(fd as i32).unwrap();
        info_attr[0] = held.descriptor().as_raw_fd() as u32;
        assert_eq!(call(OBJ_GET_INFO_BY_FD, &mut info_attr), -(EBADF as i64));
        drop(held);
        let mut pin_attr = [0u32; 24];
        pin_attr[..2].copy_from_slice(&ptr(guest.as_ptr().cast()));
        pin_attr[2] = fd as u32;
        assert_eq!(call(OBJ_PIN, &mut pin_attr), 0);
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        assert!(!fdtab::visible(fd as i32));
        let mut reopen = [0u32; 24];
        reopen[..2].copy_from_slice(&ptr(guest.as_ptr().cast()));
        let reopened = call(OBJ_GET, &mut reopen);
        assert!(reopened >= 0);
        assert!(fdtab::visible(reopened as i32));
        let mut after = [0u64; 16];
        assert_eq!(
            super::super::fs::fstat([reopened as u64, after.as_mut_ptr() as u64, 0, 0, 0, 0]),
            0
        );
        assert_eq!(&before[..2], &after[..2]);
        assert_eq!(
            super::super::fs::fcntl([reopened as u64, 1, 0, 0, 0, 0]),
            libc::FD_CLOEXEC as i64
        );
        assert_eq!(super::super::fs::close([reopened as u64, 0, 0, 0, 0, 0]), 0);
        std::fs::remove_file(&pin).unwrap();
    }
    let mut unsupported = [0u32; 24];
    assert_eq!(call(LINK_CREATE, &mut unsupported), -(EINVAL as i64));
    let private = PrivateFile::allocate(|| std::fs::File::open("/dev/null")).unwrap();
    let mut rejected = -1;
    assert_eq!(
        publish_object_with(private.as_raw_fd(), 1, libc::O_RDONLY, |fd| {
            rejected = fd;
            super::super::fd_visibility::hide(fd)?;
            fdtab::publish_typed_guest(fd)
        }),
        -(EBADF as i64)
    );
    assert_eq!(unsafe { libc::fcntl(rejected, libc::F_GETFD) }, -1);
    assert_eq!(errno::last(), EBADF);
    super::super::fd_visibility::private_closed(rejected);
    assert!(
        unsafe { libc::fcntl(private.as_raw_fd(), libc::F_GETFD) } >= 0,
        "failed guest publication must retain private owner"
    );
}

/// bpffs: only BPF_OBJ_PIN makes a file there, and only there; a pin
/// opens as no file, after `may_open`'s checks; neither a pin leaves
/// bpffs nor a file enters it; BPF_OBJ_GET checks its flags, the
/// caller's access to the pin and that it is one, and opens a map in
/// the access asked; a pin is its pinner's.
#[test]
fn bpffs_holds_only_pins_and_gets_check_flags_and_access() {
    if fdtab::isolated_kernel_test(
        "sys::bpf::tests::bpffs_holds_only_pins_and_gets_check_flags_and_access",
    ) {
        return;
    }
    crate::diag::install_signal_handlers();
    let (_view, root) = vfs::test_view();
    let bpffs = root.join("data/bpffs");
    std::fs::create_dir_all(&bpffs).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bpffs, std::fs::Permissions::from_mode(0o1777)).unwrap();
    vfs::add_mount(
        "/sys/fs/bpf",
        bpffs.clone(),
        vfs::Area::Writable,
        "bpf",
        "bpf",
    )
    .unwrap();
    use super::super::fs::{O_CREAT, O_PATH, close, openat};
    let at = LINUX_AT_FDCWD as u64;
    let open =
        |path: &std::ffi::CStr, flags: u64| openat([at, path.as_ptr() as u64, flags, 0o600, 0, 0]);
    let shut = |fd: i64| assert_eq!(close([fd as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(
        open(c"/sys/fs/bpf/made", O_CREAT | 1),
        -(errno::EACCES as i64)
    );
    let create = |flags: u32| {
        let mut map = [0u32; 24];
        map[..5].copy_from_slice(&[ARRAY, 4, 8, 2, flags]);
        call(MAP_CREATE, &mut map)
    };
    let fd = create(0);
    assert!(fd >= 0);
    let pin_at = |path: &std::ffi::CStr, fd: i64| {
        let mut attr = [0u32; 24];
        attr[..2].copy_from_slice(&ptr(path.as_ptr().cast()));
        attr[2] = fd as u32;
        call(OBJ_PIN, &mut attr)
    };
    assert_eq!(pin_at(c"/data/pinned", fd), -(EPERM as i64));
    assert_eq!(pin_at(c"/sys/fs/bpf/map", fd), 0);
    assert_eq!(pin_at(c"/sys/fs/bpf/map", fd), -(EEXIST as i64));
    // `may_open`'s order: EEXIST, ENOTDIR, then the open's EIO.
    assert_eq!(open(c"/sys/fs/bpf/map", O_CREAT | 0o200), -(EEXIST as i64));
    assert_eq!(open(c"/sys/fs/bpf/map", 0o40000), -(errno::ENOTDIR as i64));
    assert_eq!(open(c"/sys/fs/bpf/map", 0), -(errno::EIO as i64));
    let path = open(c"/sys/fs/bpf/map", O_PATH);
    assert!(path >= 0, "O_PATH: {path}");
    // Its link reopens the pin by the same rules.
    let link = std::ffi::CString::new(format!("/proc/self/fd/{path}")).unwrap();
    assert_eq!(open(&link, 0), -(errno::EIO as i64));
    shut(path);
    // A pin neither leaves bpffs nor a file enters it.
    let link = super::super::fsops::linkat([
        at,
        c"/sys/fs/bpf/map".as_ptr() as u64,
        at,
        c"/data/linked".as_ptr() as u64,
        0,
        0,
    ]);
    assert_eq!(link, -(errno::EXDEV as i64));
    // Neither by its open file (AT_EMPTY_PATH, or its /proc/self/fd
    // link), nor does an object fd (an anon inode) take a name.
    let link_fd = |fd: i64, path: &std::ffi::CStr| {
        super::super::fsops::linkat([
            fd as u64,
            c"".as_ptr() as u64,
            at,
            path.as_ptr() as u64,
            super::super::fs::AT_EMPTY_PATH,
            0,
        ])
    };
    let path = open(c"/sys/fs/bpf/map", O_PATH);
    assert!(path >= 0, "O_PATH: {path}");
    assert_eq!(link_fd(path, c"/data/linked"), -(errno::EXDEV as i64));
    assert_eq!(link_fd(path, c"/sys/fs/bpf/map"), -(EEXIST as i64));
    assert_eq!(link_fd(path, c"/sys/fs/bpf/again"), 0);
    assert!(bpffs.join("again").exists());
    shut(path);
    assert_eq!(link_fd(fd, c"/data/object"), -(errno::EXDEV as i64));
    assert_eq!(link_fd(fd, c"/sys/fs/bpf/object"), -(errno::EXDEV as i64));
    assert!(!root.join("data/object").exists());
    let proc_host = root.join("run/proc-bpf");
    std::fs::create_dir_all(&proc_host).unwrap();
    vfs::add_mount(
        "/proc",
        proc_host.canonicalize().unwrap(),
        vfs::Area::Kernfs,
        "proc",
        "proc",
    )
    .unwrap();
    let magic = std::ffi::CString::new(format!("/proc/self/fd/{fd}")).unwrap();
    let link = super::super::fsops::linkat([
        at,
        magic.as_ptr() as u64,
        at,
        c"/data/object".as_ptr() as u64,
        0x400,
        0,
    ]);
    assert_eq!(link, -(errno::EXDEV as i64));
    let rename = super::super::fsops::renameat2([
        at,
        c"/sys/fs/bpf/map".as_ptr() as u64,
        at,
        c"/data/renamed".as_ptr() as u64,
        0,
        0,
    ]);
    assert_eq!(rename, -(errno::EXDEV as i64));
    let get = |path: &std::ffi::CStr, flags: u32, path_fd: u32| {
        let mut attr = [0u32; 24];
        attr[..2].copy_from_slice(&ptr(path.as_ptr().cast()));
        attr[3] = flags;
        attr[4] = path_fd;
        call(OBJ_GET, &mut attr)
    };
    std::fs::write(bpffs.join("forged"), b"").unwrap();
    assert_eq!(get(c"/sys/fs/bpf/forged", 0, 0), -(errno::EACCES as i64));
    // A pin moved out of bpffs on the host is no bpffs inode.
    std::fs::hard_link(bpffs.join("map"), root.join("data/outside")).unwrap();
    assert_eq!(get(c"/data/outside", 0, 0), -(errno::EACCES as i64));
    for (flags, path_fd) in [(F_RDONLY | F_WRONLY, 0), (1 << 20, 0), (0, 5)] {
        assert_eq!(get(c"/sys/fs/bpf/map", flags, path_fd), -(EINVAL as i64));
    }
    // Android locks the map id on a reopened description. A separate
    // open conflicts until the first description closes.
    let first = get(c"/sys/fs/bpf/map", 0, 0);
    let second = get(c"/sys/fs/bpf/map", 0, 0);
    let lock = |fd: i64| {
        let request = [1u64, backing(fd as i32).unwrap().id() as u64, 1, 0];
        super::super::fs::fcntl([fd as u64, 37, request.as_ptr() as u64, 0, 0, 0])
    };
    assert_eq!(lock(first), 0);
    assert_eq!(lock(second), -(errno::EAGAIN as i64));
    shut(first);
    assert_eq!(lock(second), 0);
    shut(second);
    assert!(!objects_dir().join("bpf-objects").exists());
    // The access asked is the fd's: `map_get_sys_perms`.
    let (key, mut value) = (0u32.to_ne_bytes(), [0u8; 8]);
    let read = get(c"/sys/fs/bpf/map", F_RDONLY, 0);
    assert!(read >= 0, "get: {read}");
    assert_eq!(
        elem(read, MAP_LOOKUP_ELEM, key.as_ptr(), value.as_mut_ptr(), 0),
        0
    );
    assert_eq!(
        elem(read, MAP_UPDATE_ELEM, key.as_ptr(), value.as_mut_ptr(), 0),
        -(EPERM as i64)
    );
    // Restoring duplicated pins rebuilds one open description from
    // the inherited inode, without serializing a process-local map.
    let copy = super::super::fs::dup([read as u64, 0, 0, 0, 0, 0]);
    assert!(copy >= 0);
    let before = fdtab::bpf_description(read as i32).unwrap();
    let mut writer = super::super::fork_state::Writer::default();
    fdtab::save_kinds(&mut writer, &[read as i32, copy as i32]);
    let bytes = writer.into_bytes();
    let mut reader = super::super::fork_state::Reader::new(&bytes);
    fdtab::restore_kinds(&mut reader);
    assert!(reader.ok() && reader.owner_error().is_none());
    let after = fdtab::bpf_description(copy as i32).unwrap();
    assert!(!Arc::ptr_eq(&before, &after));
    assert!(Arc::ptr_eq(
        &after,
        &fdtab::bpf_description(read as i32).unwrap()
    ));
    assert_eq!(after.id, before.id);
    assert_eq!(after.access, libc::O_RDONLY);
    assert_eq!(
        elem(copy, MAP_LOOKUP_ELEM, key.as_ptr(), value.as_mut_ptr(), 0),
        0
    );
    assert_eq!(
        elem(copy, MAP_UPDATE_ELEM, key.as_ptr(), value.as_mut_ptr(), 0),
        -(EPERM as i64)
    );
    shut(copy);
    // Nor does its /proc/self/fd link reopen it, in any access.
    for flags in [0, 2] {
        let magic = std::ffi::CString::new(format!("/proc/self/fd/{read}")).unwrap();
        assert_eq!(open(&magic, flags), -(errno::ENXIO as i64));
    }
    let write = get(c"/sys/fs/bpf/map", F_WRONLY, 0);
    assert!(write >= 0, "get: {write}");
    assert_eq!(
        elem(write, MAP_UPDATE_ELEM, key.as_ptr(), value.as_mut_ptr(), 0),
        0
    );
    assert_eq!(
        elem(write, MAP_LOOKUP_ELEM, key.as_ptr(), value.as_mut_ptr(), 0),
        -(EPERM as i64)
    );
    let mut info = [0u8; 96];
    let mut info_attr = [0u32; 24];
    info_attr[0] = write as u32;
    info_attr[1] = 96;
    info_attr[2..4].copy_from_slice(&ptr(info.as_mut_ptr()));
    assert_eq!(call(OBJ_GET_INFO_BY_FD, &mut info_attr), 0);
    let id = u32::from_ne_bytes(info[4..8].try_into().unwrap());
    let own = crate::sys::procfs::fdinfo(write as i32).unwrap();
    assert!(
        own.contains("\nmap_type:\t") && own.contains(&format!("\nmap_id:\t{id}\n")),
        "{own}"
    );
    // Replacing a borrowed slot must change its access even when
    // both descriptors refer to the same cached map.
    assert_eq!(
        super::super::fs::dup3([write as u64, read as u64, 0, 0, 0, 0]),
        read
    );
    assert_eq!(
        elem(read, MAP_LOOKUP_ELEM, key.as_ptr(), value.as_mut_ptr(), 0),
        -(EPERM as i64)
    );
    assert_eq!(
        elem(read, MAP_UPDATE_ELEM, key.as_ptr(), value.as_mut_ptr(), 0),
        0
    );
    shut(read);
    shut(write);
    let created = create(F_RDONLY);
    assert!(created >= 0);
    assert_eq!(
        elem(
            created,
            MAP_UPDATE_ELEM,
            key.as_ptr(),
            value.as_mut_ptr(),
            0
        ),
        -(EPERM as i64)
    );
    shut(created);
    assert_eq!(create(F_RDONLY | F_WRONLY), -(EINVAL as i64));
    // A program's fd is read-write whatever the flags ask.
    let mut prog = [0u32; 24];
    prog[0] = 1;
    prog[1] = 1;
    let program = call(PROG_LOAD, &mut prog);
    assert!(program >= 0);
    assert_eq!(pin_at(c"/sys/fs/bpf/prog", program), 0);
    let got = get(c"/sys/fs/bpf/prog", F_RDONLY, 0);
    assert!(got >= 0, "program: {got}");
    assert_eq!(access_of(got as i32), libc::O_RDWR);
    shut(got);
    shut(program);
    // A pin netbpfload makes 0460 root:net_bw_acct: generic_permission
    // grants its group class (read-write) to a supplementary group, and
    // CAP_DAC_OVERRIDE whatever the class.
    assert_eq!(pin_at(c"/sys/fs/bpf/netd", fd), 0);
    let netd = c"/sys/fs/bpf/netd".as_ptr() as u64;
    assert_eq!(super::super::fsops::fchmodat([at, netd, 0o460, 0, 0, 0]), 0);
    assert_eq!(super::super::fsops::fchownat([at, netd, 0, 3007, 0, 0]), 0);
    let root_identity = super::super::cred::current();
    let mut identity = root_identity.clone();
    identity.uid = [1000; 4];
    identity.gid = [1000; 4];
    identity.groups = vec![3006, 3007];
    identity.cap_eff = 0;
    identity.cap_perm = 0;
    super::super::cred::init(identity.clone(), None);
    for flags in [F_RDONLY, 0] {
        let got = get(c"/sys/fs/bpf/netd", flags, 0);
        assert!(got >= 0, "supplementary group: {got}");
        shut(got);
    }
    identity.groups = vec![3006];
    super::super::cred::init(identity.clone(), None);
    assert_eq!(
        get(c"/sys/fs/bpf/netd", F_RDONLY, 0),
        -(errno::EACCES as i64)
    );
    identity.cap_eff = 1 << 1;
    super::super::cred::init(identity, None);
    let got = get(c"/sys/fs/bpf/netd", 0, 0);
    assert!(got >= 0, "CAP_DAC_OVERRIDE: {got}");
    shut(got);
    super::super::cred::init(root_identity, None);
    // The pin is its creator's, mode 0600: another uid without
    // capabilities may not open it, and its own pin is its own, less
    // its umask.
    let mut identity = super::super::cred::current();
    identity.uid = [10123; 4];
    identity.gid = [10123; 4];
    identity.groups.clear();
    identity.cap_eff = 0;
    identity.cap_perm = 0;
    super::super::cred::init(identity, None);
    assert_eq!(
        get(c"/sys/fs/bpf/map", F_RDONLY, 0),
        -(errno::EACCES as i64)
    );
    assert_eq!(open(c"/sys/fs/bpf/map", 0), -(errno::EACCES as i64));
    super::super::pstate::umask([0o200, 0, 0, 0, 0, 0]);
    assert_eq!(pin_at(c"/sys/fs/bpf/own", fd), 0);
    let own = get(c"/sys/fs/bpf/own", F_RDONLY, 0);
    assert!(own >= 0, "own pin: {own}");
    shut(own);
    let mut stat = [0u64; 16];
    let stat_at = super::super::fs::newfstatat([
        at,
        c"/sys/fs/bpf/own".as_ptr() as u64,
        stat.as_mut_ptr() as u64,
        0,
        0,
        0,
    ]);
    assert_eq!(stat_at, 0);
    // struct stat: st_mode at 16, st_uid at 24 (arm64).
    let words: &[u8] = unsafe { std::slice::from_raw_parts(stat.as_ptr().cast(), 128) };
    let word = |at: usize| u32::from_ne_bytes(words[at..at + 4].try_into().unwrap());
    assert_eq!(word(16) & 0o7777, 0o400);
    assert_eq!(word(24), 10123);
    shut(fd);
}

fn call(cmd: u64, attr: &mut [u32]) -> i64 {
    bpf([
        cmd,
        attr.as_mut_ptr() as u64,
        (attr.len() * 4) as u64,
        0,
        0,
        0,
    ])
}

fn ptr(p: *const u8) -> [u32; 2] {
    let v = p as u64;
    [v as u32, (v >> 32) as u32]
}

fn elem(fd: i64, cmd: u64, key: *const u8, value: *mut u8, flags: u64) -> i64 {
    let mut a = [0u32; 8];
    a[0] = fd as u32;
    a[2..4].copy_from_slice(&ptr(key));
    a[4..6].copy_from_slice(&ptr(value));
    a[6] = flags as u32;
    call(cmd, &mut a)
}

#[test]
fn a_hash_map_updates_looks_up_iterates_and_deletes() {
    objects_stay();
    let mut create = [0u32; 24];
    create[..5].copy_from_slice(&[HASH, 8, 4, 4, 0]);
    let fd = call(MAP_CREATE, &mut create);
    assert!(fd >= 0, "{fd}");
    // The host reader uses the same owner API on real BPF-created
    // files, including their page-aligned data area.
    let map = mapped(fd as i32).unwrap();
    assert!(map.keys().unwrap().is_empty());
    let key = |k: &u64| (k as *const u64).cast::<u8>();
    let mut v = 7u32;
    let vp = (&raw mut v).cast::<u8>();
    for k in [10u64, 20, 30] {
        assert_eq!(elem(fd, MAP_UPDATE_ELEM, key(&k), vp, 0), 0);
    }
    let mut keys = map.keys().unwrap();
    keys.sort();
    assert_eq!(keys, [10u64, 20, 30].map(|k| k.to_ne_bytes().to_vec()));
    assert_eq!(
        elem(fd, MAP_UPDATE_ELEM, key(&10), vp, BPF_NOEXIST),
        -(EEXIST as i64)
    );
    assert_eq!(elem(fd, MAP_UPDATE_ELEM, key(&40), vp, 0), 0);
    assert_eq!(elem(fd, MAP_UPDATE_ELEM, key(&50), vp, 0), -(E2BIG as i64));
    let mut out = 0u32;
    let op = (&raw mut out).cast::<u8>();
    assert_eq!(elem(fd, MAP_LOOKUP_ELEM, key(&20), op, 0), 0);
    assert_eq!(out, 7);
    assert_eq!(
        elem(fd, MAP_DELETE_ELEM, key(&20), std::ptr::null_mut(), 0),
        0
    );
    assert_eq!(elem(fd, MAP_LOOKUP_ELEM, key(&20), op, 0), -(ENOENT as i64));
    // Iteration from a missing key starts over and visits the rest.
    let (mut seen, mut k, mut next) = (Vec::new(), 999u64, 0u64);
    while elem(fd, MAP_GET_NEXT_KEY, key(&k), (&raw mut next).cast(), 0) == 0 {
        seen.push(next);
        k = next;
    }
    seen.sort();
    assert_eq!(seen, [10, 30, 40]);
    let mut keys: Vec<_> = map
        .keys()
        .unwrap()
        .iter()
        .map(|k| u64::from_ne_bytes(k.as_slice().try_into().unwrap()))
        .collect();
    keys.sort();
    assert_eq!(keys, seen);
    for k in seen {
        assert_eq!(
            map.lookup(&k.to_ne_bytes()),
            Some(7u32.to_ne_bytes().to_vec())
        );
        assert_eq!(
            elem(fd, MAP_DELETE_ELEM, key(&k), std::ptr::null_mut(), 0),
            0
        );
    }
    assert!(map.keys().unwrap().is_empty());
    // A frozen map changes through no fd, before its key is read, and
    // freezes once.
    assert_eq!(elem(fd, MAP_UPDATE_ELEM, key(&10), vp, 0), 0);
    let mut freeze = [0u32; 24];
    freeze[0] = fd as u32;
    assert_eq!(call(MAP_FREEZE, &mut freeze), 0);
    assert_eq!(call(MAP_FREEZE, &mut freeze), -(EPERM as i64));
    assert_eq!(
        elem(fd, MAP_DELETE_ELEM, key(&10), std::ptr::null_mut(), 0),
        -(EPERM as i64)
    );
    let bad = 1usize as *mut u8;
    assert_eq!(elem(fd, MAP_UPDATE_ELEM, bad, bad, 0), -(EPERM as i64));
    assert_eq!(elem(fd, MAP_LOOKUP_ELEM, key(&10), op, 0), 0);
    let mut info = [0u8; 80];
    let mut a = [0u32; 6];
    a[0] = fd as u32;
    a[1] = 80;
    a[2..4].copy_from_slice(&ptr(info.as_mut_ptr()));
    assert_eq!(call(OBJ_GET_INFO_BY_FD, &mut a), 0);
    assert_eq!(a[1], 80);
    let word = |i: usize| u32::from_ne_bytes(info[i * 4..i * 4 + 4].try_into().unwrap());
    assert_eq!([word(0), word(2), word(3), word(4)], [HASH, 8, 4, 4]);
    // SAFETY: closing the map fd.
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

/// A map's header lays out its elements inside its file, or the map
/// is mapped not at all.
#[test]
fn a_map_whose_header_overruns_its_file_is_not_mapped() {
    objects_stay();
    let mut create = [0u32; 24];
    create[..5].copy_from_slice(&[ARRAY, 4, 8, 2, 0]);
    let fd = call(MAP_CREATE, &mut create);
    assert!(fd >= 0);
    let obj = backing(fd as i32).unwrap();
    unsafe {
        (*(obj.header_address() as *mut Header)).max_entries = 1 << 30;
    }
    assert_eq!(mapped(fd as i32).err(), Some(-(EINVAL as i64)));
    let (key, mut value) = ((1u32 << 29).to_ne_bytes(), [0u8; 8]);
    assert_eq!(
        elem(fd, MAP_LOOKUP_ELEM, key.as_ptr(), value.as_mut_ptr(), 0),
        -(EINVAL as i64)
    );
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

/// epoll as `bpf_map_poll` reports (#3054): a ring buffer readable
/// while its producer is ahead of its consumer, edge-triggered once per
/// change; another map EPOLLERR; a program not pollable.
#[test]
fn epoll_polls_maps_as_bpf_map_poll() {
    objects_stay();
    use super::super::epoll::{epoll_create1, epoll_ctl, epoll_pwait};
    let mut ring = [0u32; 24];
    ring[..5].copy_from_slice(&[RINGBUF, 0, 0, PAGE as u32, 0]);
    let rb = call(MAP_CREATE, &mut ring);
    assert!(rb >= 0, "{rb}");
    let mut hash = [0u32; 24];
    hash[..5].copy_from_slice(&[HASH, 8, 4, 4, 0]);
    let map = call(MAP_CREATE, &mut hash);
    assert!(map >= 0, "{map}");
    let mut prog = [0u32; 24];
    prog[0] = 1;
    prog[1] = 1;
    let program = call(PROG_LOAD, &mut prog);
    assert!(program >= 0, "{program}");
    let ep = epoll_create1([0; 6]);
    assert!(ep >= 0);
    let ctl = |op: u64, fd: i64, events: u32| {
        let event = [events as u64, fd as u64];
        epoll_ctl([ep as u64, op, fd as u64, event.as_ptr() as u64, 0, 0])
    };
    let wait = || {
        let mut out = [0u64; 4];
        let n = epoll_pwait([ep as u64, out.as_mut_ptr() as u64, 2, 0, 0, 0]);
        (0..n.max(0) as usize)
            .map(|i| (out[2 * i] as u32, out[2 * i + 1] as i64))
            .collect::<Vec<_>>()
    };
    // A position page of the ring buffer, as its producer and consumer
    // write them.
    let position = |page: i64, value: u64| {
        let obj = backing(rb as i32).unwrap();
        unsafe { ((obj.address() + page as u64 * PAGE as u64) as *mut u64).write(value) };
    };
    assert_eq!(ctl(1, program, 1), -(EPERM as i64));
    assert_eq!(ctl(1, rb, 0x41), 0);
    assert_eq!(wait(), []);
    position(1, 8);
    assert_eq!(wait(), [(0x41, rb)]);
    assert_eq!(wait(), [(0x41, rb)]);
    position(0, 8);
    assert_eq!(wait(), []);
    position(1, 16);
    // EPOLLET: once after its change.
    assert_eq!(ctl(3, rb, 1 | 1 << 31), 0);
    assert_eq!(wait(), [(0x1, rb)]);
    assert_eq!(wait(), []);
    assert_eq!(ctl(2, rb, 0), 0);
    assert_eq!(ctl(1, map, 1), 0);
    assert_eq!(wait(), [(0x8, map)]);
    for fd in [ep, rb, map, program] {
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

#[test]
fn ring_buffers_reject_key_snapshots() {
    objects_stay();
    let mut create = [0u32; 24];
    create[..5].copy_from_slice(&[RINGBUF, 0, 0, 16384, 0]);
    let fd = call(MAP_CREATE, &mut create);
    assert!(fd >= 0);
    assert_eq!(
        mapped(fd as i32)
            .unwrap()
            .keys()
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EINVAL)
    );
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

#[test]
fn arrays_have_every_index_and_no_deletes() {
    objects_stay();
    let mut create = [0u32; 24];
    create[..5].copy_from_slice(&[PERCPU_ARRAY, 4, 8, 2, 0]);
    let fd = call(MAP_CREATE, &mut create);
    assert!(fd >= 0);
    assert_eq!(
        mapped(fd as i32).unwrap().keys().unwrap(),
        [0u32, 1].map(|k| k.to_ne_bytes().to_vec())
    );
    let mut value = vec![0u64; ncpu()];
    let vp = value.as_mut_ptr().cast::<u8>();
    let (one, two) = (1u32, 2u32);
    assert_eq!(elem(fd, MAP_LOOKUP_ELEM, (&raw const one).cast(), vp, 0), 0);
    assert!(value.iter().all(|&v| v == 0));
    value[0] = 5;
    assert_eq!(elem(fd, MAP_UPDATE_ELEM, (&raw const one).cast(), vp, 0), 0);
    value[0] = 0;
    assert_eq!(elem(fd, MAP_LOOKUP_ELEM, (&raw const one).cast(), vp, 0), 0);
    assert_eq!(value[0], 5);
    assert_eq!(
        elem(fd, MAP_DELETE_ELEM, (&raw const one).cast(), vp, 0),
        -(EINVAL as i64)
    );
    assert_eq!(
        elem(fd, MAP_LOOKUP_ELEM, (&raw const two).cast(), vp, 0),
        -(ENOENT as i64)
    );
    // SAFETY: closing the map fd.
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

/// A map's fd is an anon inode's: no read, write, seek, truncation,
/// allocation or attribute change reaches its file, whose header stays
/// as the map was made, and it stays an object's fd as a plain fd.
#[test]
fn object_fds_reach_no_file() {
    objects_stay();
    use super::super::{fs, fsops, mem};
    const ESPIPE: i64 = 29;
    let mut create = [0u32; 24];
    create[..5].copy_from_slice(&[HASH, 4, 4, 4, 0]);
    let fd = call(MAP_CREATE, &mut create);
    assert!(fd >= 0);
    assert!(matches!(fdtab::get(fd as i32), Some(fdtab::Kind::Bpf(_))));
    assert_eq!(
        fdtab::anon_name(fd as i32).as_deref(),
        Some("anon_inode:bpf-map")
    );
    let (_, st) = read_header(fd as i32).unwrap();
    let at = st.st_size - HEADER as i64 + std::mem::offset_of!(Header, max_entries) as i64;
    let many = (1u32 << 30).to_ne_bytes();
    let (bytes, fd) = (many.as_ptr() as u64, fd as u64);
    assert_eq!(fs::pwrite64([fd, bytes, 4, at as u64, 0, 0]), -ESPIPE);
    assert_eq!(fs::write([fd, bytes, 4, 0, 0, 0]), -(EINVAL as i64));
    let mut out = [0u8; 4];
    let out = out.as_mut_ptr() as u64;
    assert_eq!(fs::read([fd, out, 4, 0, 0, 0]), -(EINVAL as i64));
    assert_eq!(fs::pread64([fd, out, 4, 0, 0, 0]), -ESPIPE);
    assert_eq!(fs::lseek([fd, at as u64, 0, 0, 0, 0]), -ESPIPE);
    assert_eq!(fsops::ftruncate([fd, 0, 0, 0, 0, 0]), -(EINVAL as i64));
    assert_eq!(
        fsops::fallocate([fd, 0, 0, 16384, 0, 0]),
        -(errno::ENODEV as i64)
    );
    assert_eq!(
        fsops::fchmod([fd, 0, 0, 0, 0, 0]),
        -(errno::EOPNOTSUPP as i64)
    );
    assert_eq!(
        fsops::fchown([fd, 0, 0, 0, 0, 0]),
        -(errno::EOPNOTSUPP as i64)
    );
    let whole = st.st_size as u64;
    assert_eq!(mem::mmap([0, whole, 3, 1, fd, 0]), -ENOTSUPP);
    let (h, after) = read_header(fd as i32).unwrap();
    assert_eq!((h.max_entries, after.st_size), (4, st.st_size));
    let plain = unsafe { libc::fcntl(fd as i32, libc::F_DUPFD_CLOEXEC, 0) };
    assert!(plain >= 0 && fdtab::get(plain).is_none());
    fdtab::adopt(plain);
    assert!(matches!(fdtab::get(plain), Some(fdtab::Kind::Bpf(_))));
    fdtab::on_close(plain);
    unsafe { libc::close(plain) };
    assert_eq!(fs::close([fd, 0, 0, 0, 0, 0]), 0);
}

/// mmap maps an mmapable array's values and a ring buffer's pages, its
/// data twice over, and never the header after them: no mapping grows
/// (VM_DONTEXPAND), nor becomes writable when made read-only (no
/// VM_MAYWRITE).
#[test]
fn mmap_maps_only_mappable_data() {
    objects_stay();
    use super::super::mem;
    let page = PAGE as u64;
    let context: crate::context::GuestContext = unsafe { std::mem::zeroed() };
    let unmap = |at: i64, len: u64| {
        assert_eq!(mem::munmap(&context, [at as u64, len, 0, 0, 0, 0]), 0);
    };
    let mut create = [0u32; 24];
    create[..5].copy_from_slice(&[ARRAY, 4, 8, 4, 0]);
    let plain = call(MAP_CREATE, &mut create) as u64;
    assert_eq!(mem::mmap([0, page, 1, 1, plain, 0]), -(EINVAL as i64));
    create[4] = F_MMAPABLE;
    create[0] = HASH;
    assert_eq!(call(MAP_CREATE, &mut create), -(EINVAL as i64));
    create[0] = ARRAY;
    let fd = call(MAP_CREATE, &mut create);
    assert!(fd >= 0);
    let fd = fd as u64;
    assert_eq!(mem::mmap([0, page, 3, 2, fd, 0]), -(EINVAL as i64));
    assert_eq!(mem::mmap([0, 2 * page, 1, 1, fd, 0]), -(EINVAL as i64));
    let at = mem::mmap([0, page, 3, 1, fd, 0]);
    assert!(at > 0, "{at}");
    // SAFETY: element 1 of the mapping.
    unsafe { ((at as u64 + 8) as *mut u64).write(77) };
    let (key, mut value) = (1u32, 0u64);
    assert_eq!(
        elem(
            fd as i64,
            MAP_LOOKUP_ELEM,
            (&raw const key).cast(),
            (&raw mut value).cast(),
            0
        ),
        0
    );
    assert_eq!(value, 77);
    // MREMAP_MAYMOVE.
    assert_eq!(
        mem::mremap([at as u64, page, 2 * page, 1, 0, 0]),
        -(EFAULT as i64)
    );
    unmap(at, page);
    let at = mem::mmap([0, page, 1, 1, fd, 0]);
    assert!(at > 0, "{at}");
    assert_eq!(
        mem::mprotect([at as u64, page, 3, 0, 0, 0]),
        -(errno::EACCES as i64)
    );
    unmap(at, page);
    let mut ring = [0u32; 24];
    ring[..5].copy_from_slice(&[RINGBUF, 0, 0, PAGE as u32, 0]);
    let rb = call(MAP_CREATE, &mut ring);
    assert!(rb >= 0);
    let rb = rb as u64;
    let consumer = mem::mmap([0, page, 3, 1, rb, 0]);
    assert!(consumer > 0, "{consumer}");
    assert_eq!(
        mem::mremap([consumer as u64, page, 2 * page, 1, 0, 0]),
        -(EFAULT as i64)
    );
    unmap(consumer, page);
    assert_eq!(mem::mmap([0, 3 * page, 3, 1, rb, page]), -(EPERM as i64));
    assert_eq!(mem::mmap([0, 4 * page, 1, 1, rb, page]), -(EINVAL as i64));
    let mark = 0x5au8;
    // SAFETY: the first byte of the ring buffer's data.
    unsafe { ((backing(rb as i32).unwrap().address() + 2 * PAGE as u64) as *mut u8).write(mark) };
    let producer = mem::mmap([0, 3 * page, 1, 1, rb, page]);
    assert!(producer > 0, "{producer}");
    // SAFETY: the data's two mappings.
    unsafe {
        assert_eq!(((producer as u64 + page) as *const u8).read(), mark);
        assert_eq!(((producer as u64 + 2 * page) as *const u8).read(), mark);
    }
    assert_eq!(
        mem::mprotect([producer as u64, page, 3, 0, 0, 0]),
        -(errno::EACCES as i64)
    );
    unmap(producer, 3 * page);
    for fd in [plain, fd, rb] {
        assert_eq!(super::super::fs::close([fd, 0, 0, 0, 0, 0]), 0);
    }
}
