//! Trees whose key is absent.

use super::*;

/// Guest syscalls on a path under the test directory.
pub(super) fn at(name: &str, mut call: impl FnMut(u64) -> i64) -> i64 {
    let path = guest(name);
    call(path.as_ptr() as u64)
}

pub(super) fn open_at(name: &str, flags: u64) -> i64 {
    let fd = at(name, |path| {
        crate::sys::fs::openat([AT, path, flags, 0o644, 0, 0])
    });
    if fd >= 0 {
        assert_eq!(crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        return 0;
    }
    fd
}

/// The names getdents lists in the directory, without `.` and `..`.
pub(super) fn list(name: &str) -> Vec<String> {
    let fd = at(name, |path| {
        crate::sys::fs::openat([AT, path, 0o40000, 0, 0, 0])
    });
    assert!(fd >= 0, "{name}: {fd}");
    let mut names = Vec::new();
    let mut buffer = vec![0u8; 16 << 10];
    loop {
        let args = [
            fd as u64,
            buffer.as_mut_ptr() as u64,
            buffer.len() as u64,
            0,
            0,
            0,
        ];
        let n = crate::sys::dir::getdents64(args);
        assert!(n >= 0, "{n}");
        if n == 0 {
            break;
        }
        let mut at = 0;
        while at < n as usize {
            let length = u16::from_le_bytes([buffer[at + 16], buffer[at + 17]]) as usize;
            let name = CStr::from_bytes_until_nul(&buffer[at + 19..at + length]).unwrap();
            let name = name.to_str().unwrap().to_string();
            if name != "." && name != ".." {
                names.push(name);
            }
            at += length;
        }
    }
    assert_eq!(crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    names.sort();
    names
}

pub(super) fn kind(name: &str) -> Result<u32, i64> {
    crate::sys::fs::stat_at(AT as i32, guest(name).as_bytes(), 0x100)
        .map(|stat| (stat.st_mode & libc::S_IFMT) as u32)
}

pub(super) fn readlink(name: &str) -> Vec<u8> {
    let mut target = [0u8; 512];
    let n = at(name, |path| {
        crate::sys::fs::readlinkat([AT, path, target.as_mut_ptr() as u64, 512, 0, 0])
    });
    assert!(n > 0, "{name}: {n}");
    target[..n as usize].to_vec()
}

/// An encrypted directory `name` with a file, a subdirectory with a
/// file, a symlink and a file of a long name, under a v2 key the root
/// user added; returns the key's identifier.
pub(super) fn populate(view: &Path, name: &str, raw: &[u8]) -> [u8; 16] {
    mkdir(name);
    let dir = open(view, name);
    let identifier = add(&dir, raw, &root()).unwrap();
    let policy = v2(1, 4, 0x2, identifier);
    assert_eq!(call(&dir, SET_POLICY, &mut policy.clone(), &root()), 0);
    create(&format!("{name}/file"));
    std::fs::write(
        view.join("data/fscrypt-tests").join(name).join("file"),
        b"secret",
    )
    .unwrap();
    mkdir(&format!("{name}/sub"));
    create(&format!("{name}/sub/inner"));
    create(&format!("{name}/{}", "l".repeat(200)));
    let target = c"file";
    assert_eq!(
        at(&format!("{name}/link"), |path| {
            crate::sys::fsops::symlinkat([target.as_ptr() as u64, AT, path, 0, 0, 0])
        }),
        0
    );
    identifier
}

pub(super) const PLAIN: [&str; 3] = ["file", "link", "sub"];

pub(super) fn plain_names() -> Vec<String> {
    let mut names: Vec<String> = PLAIN.iter().map(|name| name.to_string()).collect();
    names.push("l".repeat(200));
    names.sort();
    names
}

/// A walk reads a directory's context again once a policy changed it:
/// what it found the directory had before does not hide its lock.
#[test]
fn a_walk_sees_a_policy_set_after_it_passed_the_directory() {
    let (_guard, view) = crate::vfs::test_view();
    let host = view.join("data/fscrypt-tests");
    let _ = std::fs::remove_dir_all(&host);
    std::fs::create_dir_all(&host).unwrap();
    let first = populate(view, "locked", &[0x5a; 64]);
    assert_eq!(remove(&open(view, "locked"), first, false, &root()), Ok(0));
    assert!(locking().unwrap());
    mkdir("later");
    assert_eq!(kind("later/absent"), Err(errno(errno::ENOENT)));
    let dir = open(view, "later");
    let second = add(&dir, &[0x6b; 64], &root()).unwrap();
    let policy = v2(1, 4, 0x2, second);
    assert_eq!(call(&dir, SET_POLICY, &mut policy.clone(), &root()), 0);
    assert_eq!(remove(&dir, second, false, &root()), Ok(0));
    assert_eq!(open_at("later/new", 0o101), errno(ENOKEY));
    std::fs::remove_dir_all(&host).unwrap();
}

/// The lock of a directory read without a stat of it (a walk's start,
/// or after a symlink or `..`) follows a policy set and its key's
/// removal and return after an earlier read.
#[test]
fn a_lock_read_without_a_stat_follows_the_policy_and_its_key() {
    let (_guard, view) = crate::vfs::test_view();
    let host = view.join("data/fscrypt-tests");
    let _ = std::fs::remove_dir_all(&host);
    std::fs::create_dir_all(&host).unwrap();
    let first = populate(view, "locked", &[0x5a; 64]);
    assert_eq!(remove(&open(view, "locked"), first, false, &root()), Ok(0));
    mkdir("later");
    let path = CString::new(host.join("later").as_os_str().as_bytes()).unwrap();
    assert!(matches!(path_lock(&path, None), Ok(Lock::Plain)));
    let dir = open(view, "later");
    let raw = [0x6b; 64];
    let second = add(&dir, &raw, &root()).unwrap();
    let policy = v2(1, 4, 0x2, second);
    assert_eq!(call(&dir, SET_POLICY, &mut policy.clone(), &root()), 0);
    assert!(matches!(path_lock(&path, None), Ok(Lock::Unlocked)));
    assert_eq!(remove(&dir, second, false, &root()), Ok(0));
    assert!(matches!(path_lock(&path, None), Ok(Lock::Locked(..))));
    add(&dir, &raw, &root()).unwrap();
    assert!(matches!(path_lock(&path, None), Ok(Lock::Unlocked)));
    std::fs::remove_dir_all(&host).unwrap();
}

/// A walk relative to a directory fd opened inside a directory that has
/// since been locked looks its entries up by no-key names, and by
/// plaintext ones once the key is back.
#[test]
fn a_walk_from_a_descriptor_in_a_locked_directory_takes_no_key_names() {
    let (_guard, view) = crate::vfs::test_view();
    let host = view.join("data/fscrypt-tests");
    let _ = std::fs::remove_dir_all(&host);
    std::fs::create_dir_all(&host).unwrap();
    let raw = [0x5a; 64];
    let identifier = populate(view, "shut", &raw);
    let sub = guest("shut/sub");
    let fd = crate::sys::fs::openat([AT, sub.as_ptr() as u64, 0o40000, 0, 0, 0]);
    assert!(fd >= 0, "{fd}");
    let at = |name: &str| {
        crate::sys::fs::stat_at(fd as i32, name.as_bytes(), 0x100)
            .map(|stat| (stat.st_mode & libc::S_IFMT) as u32)
    };
    let create = |name: &CStr| {
        let fd = crate::sys::fs::openat([fd as u64, name.as_ptr() as u64, 0o101, 0o644, 0, 0]);
        if fd >= 0 {
            assert_eq!(crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
            return 0;
        }
        fd
    };
    assert_eq!(at("inner"), Ok(libc::S_IFREG as u32));
    let dir = open(view, "shut");
    assert_eq!(remove(&dir, identifier, false, &root()), Ok(0));
    assert_eq!(at("inner"), Err(errno(errno::ENOENT)));
    let names = list("shut");
    let sub = names
        .iter()
        .find(|name| kind(&format!("shut/{name}")) == Ok(libc::S_IFDIR as u32))
        .unwrap();
    let inner = list(&format!("shut/{sub}"));
    assert_eq!(inner.len(), 1);
    assert_eq!(at(&inner[0]), Ok(libc::S_IFREG as u32));
    assert_eq!(create(c"new"), errno(ENOKEY));
    add(&dir, &raw, &root()).unwrap();
    assert_eq!(at("inner"), Ok(libc::S_IFREG as u32));
    assert_eq!(at(&inner[0]), Err(errno(errno::ENOENT)));
    assert_eq!(create(c"new"), 0);
    assert_eq!(crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    std::fs::remove_dir_all(&host).unwrap();
}

/// The directories walks remember hide neither the lock nor the return of
/// their key, nor a removal by no-key name.
#[test]
fn a_remembered_directory_locks_unlocks_and_goes() {
    let (_guard, view) = crate::vfs::test_view();
    let host = view.join("data/fscrypt-tests");
    let _ = std::fs::remove_dir_all(&host);
    std::fs::create_dir_all(&host).unwrap();
    let raw = [0x5a; 64];
    let identifier = populate(view, "shut", &raw);
    let twice = |name: &str| {
        let first = kind(name);
        assert_eq!(kind(name), first, "{name}");
        first
    };
    let absent = Err(errno(errno::ENOENT));
    let unlink = |name: &str, flags: u64| {
        at(name, |path| {
            crate::sys::fsops::unlinkat([AT, path, flags, 0, 0, 0])
        })
    };
    assert_eq!(twice("shut/sub/inner"), Ok(libc::S_IFREG as u32));
    let dir = open(view, "shut");
    assert_eq!(remove(&dir, identifier, false, &root()), Ok(0));
    assert_eq!(twice("shut/sub/inner"), absent);
    let names = list("shut");
    let sub = names
        .iter()
        .find(|name| kind(&format!("shut/{name}")) == Ok(libc::S_IFDIR as u32))
        .unwrap();
    let sub = format!("shut/{sub}");
    let inner = format!("{sub}/{}", list(&sub)[0]);
    assert_eq!(twice(&inner), Ok(libc::S_IFREG as u32));
    assert_eq!(unlink(&inner, 0), 0);
    assert_eq!(unlink(&sub, 0x200), 0);
    assert_eq!(twice(&inner), absent);
    add(&dir, &raw, &root()).unwrap();
    assert_eq!(twice("shut/sub/inner"), absent);
    mkdir("shut/sub");
    create("shut/sub/inner");
    assert_eq!(twice("shut/sub/inner"), Ok(libc::S_IFREG as u32));
    std::fs::remove_dir_all(&host).unwrap();
}

#[test]
fn a_locked_directory_lists_no_key_names_that_unlink() {
    let (_guard, view) = crate::vfs::test_view();
    let host = view.join("data/fscrypt-tests");
    let _ = std::fs::remove_dir_all(&host);
    std::fs::create_dir_all(&host).unwrap();
    mkdir("plain");
    create("plain/file");
    let identifier = populate(view, "locked", &[0x5a; 64]);
    let dir = open(view, "locked");
    assert_eq!(list("locked"), plain_names());
    assert_eq!(remove(&dir, identifier, false, &root()), Ok(0));
    assert!(locking().unwrap());

    // generic/397: no-key names, stable, none the plaintext; the
    // long name's is the hashed form, at most NAME_MAX.
    let names = list("locked");
    assert_eq!(names.len(), 4);
    assert_eq!(list("locked"), names);
    for name in &names {
        assert!(!plain_names().contains(name), "{name}");
        assert!(name.bytes().all(|byte| BASE64URL.contains(&byte)), "{name}");
        assert!(name.len() <= NAME_MAX);
    }
    assert!(names.iter().any(|name| name.len() == NOKEY_MAX / 3 * 4));
    let path = |name: &String| format!("locked/{name}");
    let by_kind = |wanted: u32| {
        names
            .iter()
            .filter(|name| kind(&path(name)) == Ok(wanted))
            .cloned()
            .collect::<Vec<_>>()
    };
    let (files, dirs, links) = (
        by_kind(libc::S_IFREG as u32),
        by_kind(libc::S_IFDIR as u32),
        by_kind(libc::S_IFLNK as u32),
    );
    assert_eq!((files.len(), dirs.len(), links.len()), (2, 1, 1));
    // Plaintext names and names that decode to no entry are not there.
    assert_eq!(kind("locked/file"), Err(errno(errno::ENOENT)));
    assert_eq!(
        kind("locked/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
        Err(errno(errno::ENOENT))
    );

    // fscrypt.rst: without the key, open of a regular file, every
    // create, link and rename are ENOKEY; readlink gives the no-key
    // form; stat and opening a directory work.
    let enokey = errno(ENOKEY);
    assert_eq!(open_at(&path(&files[0]), 0), enokey);
    assert_eq!(open_at(&path(&files[0]), 0o1101), enokey);
    // execve opens the file; truncate changes its size.
    let file = guest(&path(&files[0]));
    assert_eq!(
        crate::sys::exec::resolve(AT as i32, file.as_bytes(), 0).err(),
        Some(enokey)
    );
    assert_eq!(
        crate::sys::fsops::truncate([file.as_ptr() as u64, 0, 0, 0, 0, 0]),
        enokey
    );
    assert_eq!(open_at(&path(&dirs[0]), 0o40000), 0);
    assert_eq!(open_at("locked/new", 0o101), enokey);
    assert_eq!(open_at("locked/new", 0o301), enokey);
    assert_eq!(open_at(&path(&files[0]), 0o301), errno(errno::EEXIST));
    assert_eq!(
        at("locked/new", |p| crate::sys::fsops::mkdirat([
            AT, p, 0o755, 0, 0, 0
        ])),
        enokey
    );
    assert_eq!(
        at("locked/new", |p| crate::sys::fsops::mknodat([
            AT, p, 0o10644, 0, 0, 0
        ])),
        enokey
    );
    let target = c"x";
    assert_eq!(
        at("locked/new", |p| crate::sys::fsops::symlinkat([
            target.as_ptr() as u64,
            AT,
            p,
            0,
            0,
            0
        ])),
        enokey
    );
    let (plain, new, file) = (
        guest("plain/file"),
        guest("locked/new"),
        guest(&path(&files[0])),
    );
    let link = |from: &CString, to: &CString| {
        crate::sys::fsops::linkat([AT, from.as_ptr() as u64, AT, to.as_ptr() as u64, 0, 0])
    };
    let rename = |from: &CString, to: &CString| {
        let args = [AT, from.as_ptr() as u64, AT, to.as_ptr() as u64, 0, 0];
        crate::sys::fsops::renameat2(args)
    };
    assert_eq!(link(&plain, &new), enokey);
    assert_eq!(rename(&file, &new), enokey);
    assert_eq!(rename(&file, &guest("plain/moved")), enokey);
    let symlink = readlink(&path(&links[0]));
    assert_ne!(symlink, b"file");
    assert!(symlink.iter().all(|byte| BASE64URL.contains(byte)));
    // A relative lookup from the locked directory, opened by no-key name.
    let sub = guest(&path(&dirs[0]));
    let fd = crate::sys::fs::openat([AT, sub.as_ptr() as u64, 0o40000, 0, 0, 0]);
    assert!(fd >= 0);
    let inner = list(&path(&dirs[0]));
    assert_eq!(inner.len(), 1);
    let inner_name = CString::new(inner[0].clone()).unwrap();
    let unlink = |dirfd: u64, name: &CString, flags: u64| {
        crate::sys::fsops::unlinkat([dirfd, name.as_ptr() as u64, flags, 0, 0, 0])
    };
    assert_eq!(unlink(fd as u64, &inner_name, 0), 0);
    assert_eq!(crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);

    // Every entry goes by its no-key name, the long one too.
    for name in &names {
        let flags = if dirs.contains(name) { 0x200 } else { 0 };
        assert_eq!(unlink(AT, &guest(&path(name)), flags), 0, "{name}");
    }
    assert!(list("locked").is_empty());
    // The root goes, and with it the absent key: lookups stop asking.
    let roots = |identifier: [u8; 16]| {
        let table = std::fs::read_to_string(view.join("fscrypt/policies")).unwrap();
        let spec: String = identifier
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        table.contains(&format!("i{spec} "))
    };
    assert!(roots(identifier));
    assert_eq!(
        at("locked", |p| crate::sys::fsops::unlinkat([
            AT, p, 0x200, 0, 0, 0
        ])),
        0
    );
    assert!(!roots(identifier));
    // Other tests' roots are gone with their directories.
    assert!(!locking().unwrap());
    std::fs::remove_dir_all(&host).unwrap();
}

/// installd's fixupAppData reads a locked app directory's
/// `user.inode_cache` by its no-key path, as Linux keeps xattrs
/// readable without the key.
#[test]
fn a_locked_directory_s_entries_keep_their_attributes() {
    let (_guard, view) = crate::vfs::test_view();
    let host = view.join("data/fscrypt-tests");
    let _ = std::fs::remove_dir_all(&host);
    std::fs::create_dir_all(&host).unwrap();
    let identifier = populate(view, "kept", &[0x3c; 64]);
    let (name, value) = (c"user.inode_cache", 0x1234_5678_u64.to_le_bytes());
    let xattr = |nr: u64, path: &CString, value: &mut [u8]| {
        let args = [
            path.as_ptr() as u64,
            name.as_ptr() as u64,
            value.as_mut_ptr() as u64,
            value.len() as u64,
            0,
            0,
        ];
        match nr {
            8 => crate::sys::xattr::getxattr(nr, args),
            _ => crate::sys::xattr::setxattr(nr, args),
        }
    };
    assert_eq!(xattr(5, &guest("kept/sub"), &mut value.clone()), 0);
    assert_eq!(
        remove(&open(view, "kept"), identifier, false, &root()),
        Ok(0)
    );
    let sub = list("kept")
        .into_iter()
        .find(|name| kind(&format!("kept/{name}")) == Ok(libc::S_IFDIR as u32))
        .unwrap();
    let mut read = [0u8; 8];
    assert_eq!(xattr(8, &guest(&format!("kept/{sub}")), &mut read), 8);
    assert_eq!(read, value);
    // Permission checks stat a no-key directory by its host path too:
    // a create in it is refused for the key, and chdir enters it.
    assert_eq!(open_at(&format!("kept/{sub}/new"), 0o101), errno(ENOKEY));
    assert_eq!(
        at(&format!("kept/{sub}"), |path| crate::sys::fs::chdir([
            path, 0, 0, 0, 0, 0
        ])),
        0
    );
    // It names itself as its directory is locked now, by path and by fd.
    let shown = || {
        let dot = c".".as_ptr() as u64;
        let fd = crate::sys::fs::openat([AT, dot, 0o40000, 0, 0, 0]);
        let link = crate::sys::procfs::fd_link(fd as i32).unwrap();
        assert_eq!(crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        assert_eq!(crate::vfs::cwd(), Ok(link.clone()));
        link
    };
    assert_eq!(shown(), format!("{BASE}/kept/{sub}"));
    add(&open(view, "kept"), &[0x3c; 64], &root()).unwrap();
    assert_eq!(shown(), format!("{BASE}/kept/sub"));
    let top = c"/".as_ptr() as u64;
    assert_eq!(crate::sys::fs::chdir([top, 0, 0, 0, 0, 0]), 0);
    std::fs::remove_dir_all(&host).unwrap();
}

#[test]
fn a_tree_whose_key_is_present_keeps_its_names_while_another_is_absent() {
    let (_guard, view) = crate::vfs::test_view();
    let host = view.join("data/fscrypt-tests");
    let _ = std::fs::remove_dir_all(&host);
    std::fs::create_dir_all(&host).unwrap();
    populate(view, "open", &[0x4d; 64]);
    let raw = [0x6b; 64];
    let identifier = populate(view, "shut", &raw);
    let dir = open(view, "shut");
    assert_eq!(remove(&dir, identifier, false, &root()), Ok(0));
    assert!(locking().unwrap());
    // Below the directory whose key is present: the host's names, a
    // symlink's own target, new entries.
    assert_eq!(list("open/sub"), ["inner"]);
    assert_eq!(kind("open/sub/inner"), Ok(libc::S_IFREG as u32));
    assert_eq!(readlink("open/link"), b"file");
    assert_eq!(open_at("open/file", 0), 0);
    assert_eq!(open_at("open/sub/new", 0o101), 0);
    // Out of it by `..` into the locked one: no-key names again.
    assert_eq!(kind("open/sub/../../shut/file"), Err(errno(errno::ENOENT)));
    assert_eq!(open_at("open/../shut/new", 0o101), errno(ENOKEY));
    let names = list("open/../shut");
    assert_eq!(names.len(), 4);
    assert!(names.iter().all(|name| !plain_names().contains(name)));
    let file = names
        .iter()
        .find(|name| kind(&format!("shut/{name}")) == Ok(libc::S_IFREG as u32))
        .unwrap();
    assert_eq!(open_at(&format!("open/../shut/{file}"), 0), errno(ENOKEY));
    add(&dir, &raw, &root()).unwrap();
    assert!(!locking().unwrap());
    std::fs::remove_dir_all(&host).unwrap();
}

#[test]
fn kernfs_excludes_nested_data_mounts_from_its_policy_exemption() {
    use crate::vfs::{self, Area};
    let (_guard, view) = vfs::test_view();
    let sys = "/sys/fscrypt-test";
    let data = "/sys/fscrypt-test/data";
    vfs::add_mount(sys, view.join("run/kernfs"), Area::Kernfs, "sysfs", "sysfs").unwrap();
    vfs::add_mount(data, view.join("data"), Area::Writable, "/data", "bind").unwrap();
    let check = |guest| {
        let (host, area) = vfs::lookup(guest);
        off_data(&host, area).unwrap()
    };
    assert!(check("/sys/fscrypt-test/value"));
    assert!(!check("/sys/fscrypt-test/data/file"));
    assert!(vfs::remove_mount(data).unwrap());
    assert!(check("/sys/fscrypt-test/data/file"));
    assert!(vfs::remove_mount(sys).unwrap());
}

#[test]
fn a_read_only_bind_of_a_locked_directory_stays_locked() {
    let (_guard, view) = crate::vfs::test_view();
    let host = view.join("data/fscrypt-tests");
    let _ = std::fs::remove_dir_all(&host);
    std::fs::create_dir_all(&host).unwrap();
    let raw = [0x5a; 64];
    let identifier = populate(view, "shut", &raw);
    let dir = open(view, "shut");
    assert_eq!(remove(&dir, identifier, false, &root()), Ok(0));
    // An image area by its read-only flag, still on the data filesystem.
    std::fs::create_dir_all(view.join("root/mnt/fscrypt-ro")).unwrap();
    let (source, target) = (guest("shut"), c"/mnt/fscrypt-ro");
    let bind = [
        source.as_ptr() as u64,
        target.as_ptr() as u64,
        0,
        0x1000 | 1,
        0,
        0,
    ];
    assert_eq!(crate::sys::mount::mount(bind), 0);
    let names = list("../../mnt/fscrypt-ro");
    assert_eq!(names.len(), 4);
    assert!(names.iter().all(|name| !plain_names().contains(name)));
    assert_eq!(kind("../../mnt/fscrypt-ro/file"), Err(errno(errno::ENOENT)));
    let file = names
        .iter()
        .find(|name| kind(&format!("shut/{name}")) == Ok(libc::S_IFREG as u32))
        .unwrap();
    assert_eq!(
        open_at(&format!("../../mnt/fscrypt-ro/{file}"), 0),
        errno(ENOKEY)
    );
    let detach = [target.as_ptr() as u64, 2, 0, 0, 0, 0];
    assert_eq!(crate::sys::mount::umount2(detach), 0);
    add(&dir, &raw, &root()).unwrap();
    std::fs::remove_dir_all(&host).unwrap();
}
