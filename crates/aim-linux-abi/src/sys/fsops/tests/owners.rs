//! Permission checks against recorded owners.

use super::super::mode::fchmod_as;
use super::super::ownership::fchown_as;
use super::*;

#[test]
fn metadata_dac_checks_real_inode_owner_groups_caps_search_and_open_fd_rights() {
    use std::os::fd::AsRawFd;
    let (_guard, view) = crate::vfs::test_view();
    let base = format!("/data/metadata-dac-{}", std::process::id());
    let host = view.join("data").join(base.trim_start_matches("/data/"));
    std::fs::create_dir_all(host.join("private")).unwrap();
    std::fs::write(host.join("file"), b"0123456789").unwrap();
    std::fs::write(host.join("private/file"), b"private").unwrap();
    let record = |suffix: &str, uid, gid, mode| {
        let path = CString::new(host.join(suffix).as_os_str().as_encoded_bytes()).unwrap();
        attrs::record_checked(
            Host::Path(&path),
            || format!("{base}/{suffix}"),
            Attr {
                uid: Some(uid),
                gid: Some(gid),
                mode: Some(mode),
            },
        )
        .unwrap();
    };
    record("", 0, 0, 0o777);
    record("private", 3000, 3000, 0o700);
    record("private/file", 2000, 2100, 0o666);
    record("file", 2000, 2100, 0o660);
    let mut owner_id = crate::sys::cred::Identity::default();
    owner_id.uid = [2000; 4];
    owner_id.gid = [2000; 4];
    owner_id.cap_eff = 0;
    let mut foreign = owner_id.clone();
    foreign.uid = [4000; 4];
    foreign.gid = [4000; 4];
    let file = c(&format!("{base}/file"));
    let private = c(&format!("{base}/private/file"));
    let chmod = |path: &CString, mode, id: &crate::sys::cred::Identity| {
        fchmodat_as([AT, path.as_ptr() as u64, mode, 0, 0, 0], id)
    };
    assert_eq!(chmod(&file, 0o777, &foreign), -EPERM);
    assert_eq!(owner(&format!("{base}/file")), (2000, 2100, 0o660));
    let mut fs_owner = foreign.clone();
    fs_owner.uid[attrs::FS] = 2000;
    assert_eq!(chmod(&file, 0o660, &fs_owner), 0);
    let mut root_without_caps = foreign.clone();
    root_without_caps.uid = [0; 4];
    assert_eq!(chmod(&file, 0o777, &root_without_caps), -EPERM);
    assert_eq!(
        chmod(&private, 0o777, &owner_id),
        -(crate::errno::EACCES as i64)
    );
    assert_eq!(chmod(&file, 0o6760, &owner_id), 0);
    assert_eq!(owner(&format!("{base}/file")).2, 0o4760);
    owner_id.groups = vec![2100];
    assert_eq!(chmod(&file, 0o2760, &owner_id), 0);
    assert_eq!(owner(&format!("{base}/file")).2, 0o2760);
    let mut privileged = foreign.clone();
    privileged.cap_eff = 1 << 3;
    assert_eq!(chmod(&file, 0o660, &privileged), 0);
    let chown = |uid, gid, id: &crate::sys::cred::Identity| {
        fchownat_as([AT, file.as_ptr() as u64, uid, gid, 0, 0], id)
    };
    assert_eq!(chown(4000, u32::MAX as u64, &owner_id), -EPERM);
    assert_eq!(chown(u32::MAX as u64, 2300, &owner_id), -EPERM);
    owner_id.groups.push(2300);
    assert_eq!(chown(u32::MAX as u64, 2300, &owner_id), 0);
    assert_eq!(owner(&format!("{base}/file")).1, 2300);
    assert_eq!(chown(2000, 2300, &foreign), -EPERM);
    privileged.cap_eff = 1;
    assert_eq!(chown(5000, 5100, &privileged), 0);
    assert_eq!(owner(&format!("{base}/file")).0, 5000);
    assert_eq!(
        truncate_as([file.as_ptr() as u64, 3, 0, 0, 0, 0], &foreign),
        -(crate::errno::EACCES as i64)
    );
    assert_eq!(std::fs::metadata(host.join("file")).unwrap().len(), 10);
    foreign.groups = vec![5100];
    assert_eq!(
        truncate_as([file.as_ptr() as u64, 3, 0, 0, 0, 0], &foreign),
        0
    );
    let rw = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(host.join("file"))
        .unwrap();
    let ro = std::fs::File::open(host.join("file")).unwrap();
    crate::sys::fdtab::publish_guest(rw.as_raw_fd()).unwrap();
    crate::sys::fdtab::publish_guest(ro.as_raw_fd()).unwrap();
    record("file", 5000, 5100, 0o000);
    foreign.groups.clear();
    assert_eq!(
        fchmod_as([rw.as_raw_fd() as u64, 0o777, 0, 0, 0, 0], &foreign),
        -EPERM
    );
    assert_eq!(
        fchown_as(
            [rw.as_raw_fd() as u64, 4000, u32::MAX as u64, 0, 0, 0],
            &foreign
        ),
        -EPERM
    );
    assert_eq!(
        truncate_as([file.as_ptr() as u64, 2, 0, 0, 0, 0], &foreign),
        -(crate::errno::EACCES as i64)
    );
    assert_eq!(
        ftruncate_as([rw.as_raw_fd() as u64, 2, 0, 0, 0, 0], &foreign),
        0
    );
    assert_eq!(std::fs::metadata(host.join("file")).unwrap().len(), 2);
    assert_eq!(
        ftruncate_as([ro.as_raw_fd() as u64, 0, 0, 0, 0, 0], &foreign),
        -(EINVAL as i64)
    );
    privileged.cap_eff = 1 << 3;
    assert_eq!(
        fchmod_as([ro.as_raw_fd() as u64, 0o640, 0, 0, 0, 0], &privileged),
        0
    );
    let path_fd = openat([AT, file.as_ptr() as u64, 0o10000000, 0, 0, 0]);
    assert!(path_fd >= 0);
    assert_eq!(
        fchown_as(
            [path_fd as u64, 5000, u32::MAX as u64, 0, 0, 0],
            &privileged
        ),
        -(crate::errno::EBADF as i64)
    );
    let mut current_owner = owner_id.clone();
    current_owner.uid = [5000; 4];
    assert_eq!(
        fchownat_as(
            [
                path_fd as u64,
                c"".as_ptr() as u64,
                5000,
                u32::MAX as u64,
                AT_EMPTY_PATH,
                0
            ],
            &current_owner
        ),
        0
    );
    assert_eq!(crate::sys::fs::close([path_fd as u64, 0, 0, 0, 0, 0]), 0);
    let cap_name = c"dev.aim.xattr.security.capability";
    let caps = [
        0x01u8, 0, 0, 0x02, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    assert_eq!(
        unsafe {
            libc::fsetxattr(
                rw.as_raw_fd(),
                cap_name.as_ptr(),
                caps.as_ptr().cast(),
                caps.len(),
                0,
                0,
            )
        },
        0
    );
    assert_eq!(
        fchown_as(
            [rw.as_raw_fd() as u64, 5000, u32::MAX as u64, 0, 0, 0],
            &current_owner
        ),
        0
    );
    assert_eq!(
        unsafe {
            libc::fgetxattr(
                rw.as_raw_fd(),
                cap_name.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                0,
            )
        },
        -1
    );
    assert_eq!(errno::last() as i64, ENODATA);
    record("file", 5000, 5100, 0o6750);
    assert_eq!(
        unsafe {
            libc::fsetxattr(
                rw.as_raw_fd(),
                cap_name.as_ptr(),
                caps.as_ptr().cast(),
                caps.len(),
                0,
                0,
            )
        },
        0
    );
    let mut keep_setid = foreign.clone();
    keep_setid.cap_eff = 1 << 4;
    assert_eq!(
        ftruncate_as([rw.as_raw_fd() as u64, 1, 0, 0, 0, 0], &keep_setid),
        0
    );
    assert_eq!(owner(&format!("{base}/file")).2, 0o6750);
    assert_eq!(
        unsafe {
            libc::fgetxattr(
                rw.as_raw_fd(),
                cap_name.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                0,
            )
        },
        -1
    );
    assert_eq!(errno::last() as i64, ENODATA);
    assert_eq!(
        fchmod_as([u64::MAX, 0, 0, 0, 0, 0], &foreign),
        -(crate::errno::EBADF as i64)
    );
    assert_eq!(
        fchownat_as([AT, file.as_ptr() as u64, 0, 0, 0x8000, 0], &foreign),
        -(EINVAL as i64)
    );
    let mut root = crate::sys::cred::Identity::default();
    root.uid = [0; 4];
    assert_eq!(chmod(&file, 0o640, &root), 0);
    crate::sys::fdtab::withdraw_guest(rw.as_raw_fd()).unwrap();
    crate::sys::fdtab::on_close(rw.as_raw_fd());
    crate::sys::fdtab::withdraw_guest(ro.as_raw_fd()).unwrap();
    crate::sys::fdtab::on_close(ro.as_raw_fd());
    drop(rw);
    drop(ro);
    std::fs::remove_dir_all(host).unwrap();
}

#[test]
fn recorded_setgid_parent_survives_atomic_replacement_and_nested_creation() {
    let (_view, _) = vfs::test_view();
    let base = format!("/data/setgid-creation-{}", std::process::id());
    let parent = c(&base);
    assert_eq!(mkdirat([AT, parent.as_ptr() as u64, 0o750, 0, 0, 0]), 0);
    let (uid, gid) = attrs::ids(attrs::FS);
    let inherited = if gid == 2000 { 2001 } else { 2000 };
    chown(&base, uid, inherited);
    chmod(&base, 0o2750);
    let target = format!("{base}/atomic.state");
    let temporary = format!("{target}.new");
    for _ in 0..3 {
        create(&temporary);
        chmod(&temporary, 0o640);
        let source = c(&temporary);
        let destination = c(&target);
        assert_eq!(
            renameat2([
                AT,
                source.as_ptr() as u64,
                AT,
                destination.as_ptr() as u64,
                0,
                0
            ]),
            0
        );
        assert_eq!(owner(&target), (uid, inherited, 0o640));
    }
    // Reopening an existing inode must not reassign the creator's fs gid.
    chown(&target, uid, 2010);
    let destination = c(&target);
    let fd = openat([AT, destination.as_ptr() as u64, 0o1 | 0o100, 0o600, 0, 0]);
    assert!(fd >= 0);
    assert_eq!(crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(owner(&target).1, 2010);
    let nested = format!("{base}/nested");
    let child = c(&nested);
    assert_eq!(mkdirat([AT, child.as_ptr() as u64, 0o700, 0, 0, 0]), 0);
    assert_eq!(owner(&nested), (uid, inherited, 0o2700));
    create(&format!("{nested}/file"));
    assert_eq!(owner(&format!("{nested}/file")).1, inherited);
    // A directory fd and a followed symlink select the same real parent.
    let directory = openat([AT, parent.as_ptr() as u64, 0o200000, 0, 0, 0]);
    assert!(directory >= 0);
    let name = c("relative");
    let fd = openat([
        directory as u64,
        name.as_ptr() as u64,
        0o1 | 0o100 | 0o200,
        0o600,
        0,
        0,
    ]);
    assert!(fd >= 0);
    // Closed through the layer, which forgets their descriptions: a raw
    // close would leave them for another test's descriptor of the
    // same number (#2113).
    assert_eq!(crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(crate::sys::fs::close([directory as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(owner(&format!("{base}/relative")).1, inherited);
    let alias = format!("{base}-symlink");
    let alias_name = c(&alias);
    assert_eq!(
        symlinkat([
            parent.as_ptr() as u64,
            AT,
            alias_name.as_ptr() as u64,
            0,
            0,
            0
        ]),
        0
    );
    let linked = c(&format!("{alias}/linked-dir"));
    assert_eq!(mkdirat([AT, linked.as_ptr() as u64, 0o700, 0, 0, 0]), 0);
    assert_eq!(
        owner(&format!("{base}/linked-dir")),
        (uid, inherited, 0o2700)
    );
    create(&format!("{alias}/through-link"));
    assert_eq!(owner(&format!("{base}/through-link")).1, inherited);
    // Non-setgid parent creation continues to use the creator's fs gid.
    chmod(&base, 0o750);
    create(&format!("{base}/ordinary"));
    assert_eq!(owner(&format!("{base}/ordinary")).1, gid);
    let resolved = vfs::resolve(LINUX_AT_FDCWD, base.as_bytes(), true).unwrap();
    let bind_alias = format!("{base}-bind");
    vfs::add_mount(
        &bind_alias,
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(resolved.host.as_bytes())),
        resolved.area,
        &base,
        "bind",
    )
    .unwrap();
    chmod(&base, 0o2750);
    let bound = c(&format!("{bind_alias}/bound-dir"));
    assert_eq!(mkdirat([AT, bound.as_ptr() as u64, 0o700, 0, 0, 0]), 0);
    assert_eq!(
        owner(&format!("{base}/bound-dir")),
        (uid, inherited, 0o2700)
    );
    create(&format!("{bind_alias}/through-bind"));
    assert_eq!(owner(&format!("{base}/through-bind")).1, inherited);
    assert!(vfs::remove_mount(&bind_alias).unwrap());
    let resolved_alias = vfs::resolve(LINUX_AT_FDCWD, alias.as_bytes(), false).unwrap();
    std::fs::remove_file(std::path::Path::new(std::ffi::OsStr::from_bytes(
        resolved_alias.host.as_bytes(),
    )))
    .unwrap();
    std::fs::remove_dir_all(std::path::Path::new(std::ffi::OsStr::from_bytes(
        resolved.host.as_bytes(),
    )))
    .unwrap();
}

#[test]
fn owners_live_on_the_inode() {
    let (_view, dir) = vfs::test_view();
    let base = format!("/data/attrs-{}", std::process::id());
    let p = c(&base);
    assert_eq!(mkdirat([AT, p.as_ptr() as u64, 0o771, 0, 0, 0]), 0);
    chown(&base, 1000, 1000);
    chmod(&base, 0o771);
    assert_eq!(owner(&base), (1000, 1000, 0o771));

    // Created files belong to the creator (root here) until chowned.
    let (a, b) = (format!("{base}/a"), format!("{base}/b"));
    create(&a);
    assert_eq!(owner(&a).0, 0);
    chown(&a, 10123, 10123);
    chmod(&a, 0o640);
    assert_eq!(owner(&a), (10123, 10123, 0o640));
    create(&b);
    chown(&b, 2000, 2001);

    // A rename, an exchange and a hard link keep each inode's owner.
    let moved = c(&format!("{base}/moved"));
    let pa = c(&a);
    assert_eq!(
        renameat2([AT, pa.as_ptr() as u64, AT, moved.as_ptr() as u64, 0, 0]),
        0
    );
    assert_eq!(owner(&format!("{base}/moved")), (10123, 10123, 0o640));
    let pb = c(&b);
    let swap = [AT, pb.as_ptr() as u64, AT, moved.as_ptr() as u64, 2, 0];
    assert_eq!(renameat2(swap), 0);
    assert_eq!(owner(&b), (10123, 10123, 0o640));
    assert_eq!(owner(&format!("{base}/moved")).0, 2000);
    let link = c(&format!("{base}/link"));
    assert_eq!(
        linkat([AT, pb.as_ptr() as u64, AT, link.as_ptr() as u64, 0, 0]),
        0
    );
    assert_eq!(owner(&format!("{base}/link")), (10123, 10123, 0o640));

    // A file created read-only gets its owner too.
    let ro = c(&format!("{base}/ro"));
    let fd = crate::sys::fs::openat([AT, ro.as_ptr() as u64, 0o100 | 0o200, 0o444, 0, 0]);
    assert!(fd >= 0);
    // SAFETY: the fd just opened.
    assert_eq!(crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    chown(&format!("{base}/ro"), 1013, 1013);
    assert_eq!(owner(&format!("{base}/ro")), (1013, 1013, 0o444));

    // A FIFO and a symlink carry their own owner.
    let fifo = c(&format!("{base}/fifo"));
    assert_eq!(
        mknodat([
            AT,
            fifo.as_ptr() as u64,
            libc::S_IFIFO as u64 | 0o600,
            0,
            0,
            0
        ]),
        0
    );
    chown(&format!("{base}/fifo"), 1036, 1036);
    assert_eq!(owner(&format!("{base}/fifo")).0, 1036);
    let sym = c(&format!("{base}/sym"));
    let target = c("b");
    assert_eq!(
        symlinkat([target.as_ptr() as u64, AT, sym.as_ptr() as u64, 0, 0, 0]),
        0
    );
    chown(&format!("{base}/sym"), 1001, 1001);
    assert_eq!(owner(&format!("{base}/sym")).0, 1001);
    assert_eq!(owner(&b).0, 10123);

    assert!(!dir.join("run/fs-attrs").exists());
    assert_eq!(owner(&b), (10123, 10123, 0o640));
    assert_eq!(owner(&base), (1000, 1000, 0o771));
}
