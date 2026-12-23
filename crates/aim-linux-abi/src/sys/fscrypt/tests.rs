use super::*;
use aim_storage::fscrypt::{DIRECT_KEY, IV_INO_LBLK_64};
use std::path::Path;

mod locked;

use locked::{PLAIN, at, kind, list, open_at, plain_names, populate, readlink};

const AT: u64 = crate::vfs::LINUX_AT_FDCWD as u64;
const BASE: &str = "/data/fscrypt-tests";

fn identity(uid: u32, cap_eff: u64) -> Identity {
    Identity {
        uid: [uid; 4],
        cap_eff,
        ..Default::default()
    }
}
fn root() -> Identity {
    identity(0, !0)
}
fn guest(name: &str) -> CString {
    CString::new(format!("{BASE}/{name}")).unwrap()
}
fn open(view: &Path, name: &str) -> std::fs::File {
    std::fs::File::open(view.join("data/fscrypt-tests").join(name)).unwrap()
}
fn call(file: &std::fs::File, request: u64, arg: &mut [u8], id: &Identity) -> i64 {
    ioctl_as(file.as_raw_fd(), request, arg.as_mut_ptr() as u64, id).unwrap()
}
fn mkdir(name: &str) {
    let path = guest(name);
    let args = [AT, path.as_ptr() as u64, 0o755, 0, 0, 0];
    assert_eq!(super::super::fsops::mkdirat(args), 0, "{name}");
}
fn create(name: &str) {
    let path = guest(name);
    let fd = super::super::fs::openat([AT, path.as_ptr() as u64, 0o101, 0o644, 0, 0]);
    assert!(fd >= 0, "{name}: {fd}");
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}
fn v1(contents: u8, filenames: u8, flags: u8, descriptor: u8) -> Vec<u8> {
    [&[0, contents, filenames, flags][..], &[descriptor; 8]].concat()
}
fn v2(contents: u8, filenames: u8, flags: u8, identifier: [u8; 16]) -> Vec<u8> {
    [
        &[2, contents, filenames, flags, 0, 0, 0, 0][..],
        &identifier,
    ]
    .concat()
}
fn get_ex(file: &std::fs::File, size: u64) -> Result<Vec<u8>, i64> {
    let mut arg = [&size.to_le_bytes()[..], &[0; 24]].concat();
    match call(file, GET_POLICY_EX, &mut arg, &root()) {
        0 => {
            let size = u64::from_le_bytes(arg[..8].try_into().unwrap()) as usize;
            Ok(arg[8..8 + size].to_vec())
        }
        error => Err(error),
    }
}
fn nonce(file: &std::fs::File) -> Result<[u8; 16], i64> {
    let mut arg = [0u8; 16];
    match call(file, GET_NONCE, &mut arg, &root()) {
        0 => Ok(arg),
        error => Err(error),
    }
}
fn key_arg(identifier: [u8; 16]) -> Vec<u8> {
    let mut arg = vec![0u8; 128];
    arg[0] = 2;
    arg[8..24].copy_from_slice(&identifier);
    arg
}
fn add(file: &std::fs::File, raw: &[u8], id: &Identity) -> Result<[u8; 16], i64> {
    let mut arg = key_arg([0; 16]);
    arg.truncate(80);
    arg[40..44].copy_from_slice(&(raw.len() as u32).to_le_bytes());
    arg.extend_from_slice(raw);
    match call(file, ADD_KEY, &mut arg, id) {
        0 => Ok(arg[8..24].try_into().unwrap()),
        error => Err(error),
    }
}
fn status(file: &std::fs::File, identifier: [u8; 16], id: &Identity) -> [u32; 3] {
    let mut arg = key_arg(identifier);
    assert_eq!(call(file, GET_KEY_STATUS, &mut arg, id), 0);
    let word = |at: usize| u32::from_le_bytes(arg[at..at + 4].try_into().unwrap());
    [word(64), word(68), word(72)]
}
fn remove(
    file: &std::fs::File,
    identifier: [u8; 16],
    all: bool,
    id: &Identity,
) -> Result<u32, i64> {
    let mut arg = key_arg(identifier);
    arg.truncate(64);
    let request = if all {
        REMOVE_KEY_ALL_USERS
    } else {
        REMOVE_KEY
    };
    match call(file, request, &mut arg, id) {
        0 => Ok(u32::from_le_bytes(arg[40..44].try_into().unwrap())),
        error => Err(error),
    }
}
fn add_v1(file: &std::fs::File, descriptor: u8) {
    let mut arg = vec![0u8; 80 + 32];
    arg[0] = 1;
    arg[8..16].copy_from_slice(&[descriptor; 8]);
    arg[40] = 32;
    assert_eq!(call(file, ADD_KEY, &mut arg, &root()), 0);
}
fn errno(error: Errno) -> i64 {
    -(error as i64)
}

#[test]
fn keyring_identifies_v2_keys_and_tracks_users() {
    let (_guard, view) = crate::vfs::test_view();
    let _ = std::fs::remove_dir_all(view.join("data/fscrypt-tests"));
    std::fs::create_dir_all(view.join("data/fscrypt-tests/keys")).unwrap();
    let dir = open(view, "keys");
    let raw = [0x42u8; 64];
    let (user, other) = (identity(1000, 0), identity(1001, 0));
    let identifier = add(&dir, &raw, &user).unwrap();
    assert_eq!(identifier, aim_storage::fscrypt::key_identifier(&raw));
    // status, status_flags (ADDED_BY_SELF), user_count.
    assert_eq!(status(&dir, identifier, &user), [2, 1, 1]);
    assert_eq!(status(&dir, identifier, &other), [2, 0, 1]);
    assert_eq!(add(&dir, &raw, &other), Ok(identifier));
    assert_eq!(status(&dir, identifier, &other), [2, 1, 2]);
    // Removing a claim the caller does not hold, or for all users
    // without CAP_SYS_ADMIN.
    assert_eq!(remove(&dir, identifier, false, &root()), Err(errno(ENOKEY)));
    assert_eq!(
        remove(&dir, identifier, true, &user),
        Err(errno(errno::EACCES))
    );
    // OTHER_USERS, then gone.
    assert_eq!(remove(&dir, identifier, false, &user), Ok(0x2));
    assert_eq!(status(&dir, identifier, &user), [2, 0, 1]);
    assert_eq!(remove(&dir, identifier, false, &other), Ok(0));
    assert_eq!(status(&dir, identifier, &other), [1, 0, 0]);
    assert_eq!(remove(&dir, identifier, false, &other), Err(errno(ENOKEY)));
    add(&dir, &raw, &user).unwrap();
    add(&dir, &raw, &other).unwrap();
    assert_eq!(remove(&dir, identifier, true, &root()), Ok(0));
    assert_eq!(status(&dir, identifier, &user), [1, 0, 0]);

    // Argument errors.
    assert_eq!(add(&dir, &raw[..15], &user), Err(errno(errno::EINVAL)));
    assert_eq!(add(&dir, &[1; 65], &user), Err(errno(errno::EINVAL)));
    let mut bad = key_arg([0; 16]);
    bad[0] = 3;
    assert_eq!(
        call(&dir, GET_KEY_STATUS, &mut bad, &user),
        errno(errno::EINVAL)
    );
    let mut bad = key_arg(identifier);
    bad[40] = 1;
    assert_eq!(
        call(&dir, GET_KEY_STATUS, &mut bad, &user),
        errno(errno::EINVAL)
    );
    // A v1 key needs CAP_SYS_ADMIN to add or remove, and has no users.
    let mut v1_key = vec![0u8; 80 + 32];
    v1_key[0] = 1;
    v1_key[8..16].copy_from_slice(&[9; 8]);
    v1_key[40] = 32;
    assert_eq!(
        call(&dir, ADD_KEY, &mut v1_key.clone(), &user),
        errno(errno::EACCES)
    );
    assert_eq!(call(&dir, ADD_KEY, &mut v1_key, &root()), 0);
    let mut v1_status = vec![0u8; 128];
    v1_status[..40].copy_from_slice(&v1_key[..40]);
    assert_eq!(call(&dir, GET_KEY_STATUS, &mut v1_status, &user), 0);
    assert_eq!(&v1_status[64..76], &[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let mut v1_remove = v1_status[..64].to_vec();
    assert_eq!(
        call(&dir, REMOVE_KEY, &mut v1_remove, &user),
        errno(errno::EACCES)
    );
    assert_eq!(call(&dir, REMOVE_KEY, &mut v1_remove, &root()), 0);
    // A provisioning key by serial: none exists.
    let mut serial = key_arg([0; 16]);
    serial.truncate(80);
    serial[44] = 1;
    assert_eq!(call(&dir, ADD_KEY, &mut serial, &user), errno(ENOKEY));
}

#[test]
fn policies_are_set_on_empty_directories_and_inherited() {
    let (_guard, view) = crate::vfs::test_view();
    let host = view.join("data/fscrypt-tests");
    let _ = std::fs::remove_dir_all(&host);
    std::fs::create_dir_all(&host).unwrap();
    for name in ["v1", "v2", "plain", "busy", "other"] {
        mkdir(name);
    }
    create("busy/file");
    create("plain/file");
    let (v1_dir, v2_dir, plain) = (open(view, "v1"), open(view, "v2"), open(view, "plain"));
    let policy = v1(1, 4, 0x2, 1);
    // Its key, without which nothing can be created below it.
    add_v1(&v1_dir, 1);

    // generic/396 and fscrypt.rst's errors.
    let set = |file: &std::fs::File, policy: &[u8], id: &Identity| {
        call(file, SET_POLICY, &mut policy.to_vec(), id)
    };
    assert_eq!(
        ioctl_as(v1_dir.as_raw_fd(), SET_POLICY, 1, &root()),
        Some(errno(errno::EFAULT))
    );
    let mut bad_version = policy.clone();
    bad_version[0] = 1;
    assert_eq!(set(&v1_dir, &bad_version, &root()), errno(errno::EINVAL));
    assert_eq!(set(&v1_dir, &v1(1, 1, 0, 1), &root()), errno(errno::EINVAL));
    assert_eq!(
        set(&v1_dir, &v1(1, 4, 0x20, 1), &root()),
        errno(errno::EINVAL)
    );
    // DIRECT_KEY needs Adiantum; the IV_INO_LBLK flags need v2.
    assert_eq!(
        set(&v1_dir, &v1(1, 4, DIRECT_KEY, 1), &root()),
        errno(errno::EINVAL)
    );
    assert_eq!(
        set(&v1_dir, &v1(1, 4, IV_INO_LBLK_64, 1), &root()),
        errno(errno::EINVAL)
    );
    assert_eq!(
        set(&open(view, "busy/file"), &policy, &root()),
        errno(errno::ENOTDIR)
    );
    assert_eq!(set(&open(view, "busy"), &policy, &root()), errno(ENOTEMPTY));
    assert_eq!(
        set(&v1_dir, &policy, &identity(1000, 0)),
        errno(errno::EACCES)
    );
    assert_eq!(get_ex(&v1_dir, 24), Err(errno(errno::ENODATA)));
    assert_eq!(nonce(&plain), Err(errno(errno::ENODATA)));

    // generic/395: set, get back, set again; a different policy is EEXIST.
    // An entry made and removed before leaves no directory without one.
    mkdir("v1/before");
    std::fs::remove_dir(host.join("v1/before")).unwrap();
    assert_eq!(set(&v1_dir, &policy, &root()), 0);
    assert_eq!(set(&v1_dir, &policy, &identity(0, 0)), 0);
    assert_eq!(
        set(&v1_dir, &v1(1, 4, 0x3, 1), &root()),
        errno(errno::EEXIST)
    );
    assert_eq!(get_ex(&v1_dir, 12), Ok(policy.clone()));
    assert_eq!(get_ex(&v1_dir, 11), Err(errno(EOVERFLOW)));
    let mut legacy = [0u8; 12];
    assert_eq!(call(&v1_dir, GET_POLICY, &mut legacy, &root()), 0);
    assert_eq!(legacy.to_vec(), policy);

    // v2: the key must be added by the setter (or CAP_FOWNER).
    let identifier = aim_storage::fscrypt::key_identifier(&[7; 32]);
    let policy2 = v2(1, 4, 0x2, identifier);
    let no_fowner = identity(0, 0);
    assert_eq!(set(&v2_dir, &policy2, &no_fowner), errno(ENOKEY));
    let mut reserved = policy2.clone();
    reserved[6] = 1;
    assert_eq!(set(&v2_dir, &reserved, &root()), errno(errno::EINVAL));
    let both = v2(1, 4, DIRECT_KEY | IV_INO_LBLK_64, identifier);
    assert_eq!(set(&v2_dir, &both, &root()), errno(errno::EINVAL));
    add(&v2_dir, &[7; 32], &no_fowner).unwrap();
    assert_eq!(set(&v2_dir, &policy2, &no_fowner), 0);
    assert_eq!(get_ex(&v2_dir, 24), Ok(policy2.clone()));
    assert_eq!(
        call(&v2_dir, GET_POLICY, &mut legacy, &root()),
        errno(errno::EINVAL)
    );
    assert_eq!(
        set(&open(view, "other"), &v2(1, 10, 0, identifier), &root()),
        0
    );

    // Inheritance with fresh nonces (generic/399); special files are not encrypted.
    mkdir("v1/sub");
    create("v1/sub/a");
    create("v1/b");
    let target = c"b";
    let link = guest("v1/link");
    assert_eq!(
        super::super::fsops::symlinkat([target.as_ptr() as u64, AT, link.as_ptr() as u64, 0, 0, 0]),
        0
    );
    let fifo = guest("v1/fifo");
    assert_eq!(
        super::super::fsops::mknodat([AT, fifo.as_ptr() as u64, 0o10644, 0, 0, 0]),
        0
    );
    let mut nonces = vec![nonce(&v1_dir).unwrap()];
    for name in ["v1/sub", "v1/sub/a", "v1/b"] {
        let file = open(view, name);
        assert_eq!(get_ex(&file, 24), Ok(policy.clone()), "{name}");
        nonces.push(nonce(&file).unwrap());
    }
    let host_path =
        |name: &str| CString::new(host.join(name).into_os_string().into_encoded_bytes()).unwrap();
    assert!(context(Host::Path(&host_path("v1/link"))).is_some());
    assert!(context(Host::Path(&host_path("v1/fifo"))).is_none());
    nonces.sort();
    nonces.dedup();
    assert_eq!(nonces.len(), 4);

    // FS_ENCRYPT_FL and STATX_ATTR_ENCRYPTED.
    let mut flags = 0u32;
    let flags_arg = (&mut flags as *mut u32) as u64;
    let b = open(view, "v1/b");
    assert_eq!(
        super::super::fileattr::ioctl(b.as_raw_fd(), super::super::fileattr::GETFLAGS, flags_arg),
        Some(0)
    );
    assert_eq!(flags & ENCRYPTED, ENCRYPTED);
    let mut statx = [0u8; 256];
    let b_path = guest("v1/b");
    let statx_args = |path: &CString, out: &mut [u8; 256]| {
        [
            AT,
            path.as_ptr() as u64,
            0,
            0xfff,
            out.as_mut_ptr() as u64,
            0,
        ]
    };
    assert_eq!(super::super::fs::statx(statx_args(&b_path, &mut statx)), 0);
    assert_eq!(statx[9] & 0x08, 0x08);
    let plain_path = guest("plain/file");
    assert_eq!(
        super::super::fs::statx(statx_args(&plain_path, &mut statx)),
        0
    );
    assert_eq!(statx[9] & 0x08, 0);

    // generic/398-like moves: EXDEV into a directory of another policy,
    // or of an unencrypted file into an encrypted one; out of one is
    // allowed, as are special files.
    let path = |name: &str| guest(name);
    let rename = |from: &str, to: &str, flags: u64| {
        let (from, to) = (path(from), path(to));
        super::super::fsops::renameat2([AT, from.as_ptr() as u64, AT, to.as_ptr() as u64, flags, 0])
    };
    let link = |from: &str, to: &str| {
        let (from, to) = (path(from), path(to));
        super::super::fsops::linkat([AT, from.as_ptr() as u64, AT, to.as_ptr() as u64, 0, 0])
    };
    let exdev = errno(errno::EXDEV);
    assert_eq!(rename("v1/b", "v2/b", 0), exdev);
    assert_eq!(rename("plain/file", "v1/file", 0), exdev);
    assert_eq!(link("plain/file", "v1/file"), exdev);
    assert_eq!(link("v1/b", "v2/b"), exdev);
    assert_eq!(rename("v1/fifo", "v2/fifo", 0), 0);
    create("v2/c");
    // RENAME_EXCHANGE checks both directions.
    assert_eq!(rename("plain/file", "v2/c", 2), exdev);
    assert_eq!(link("v1/b", "v1/sub/b"), 0);
    assert_eq!(rename("v1/sub/a", "plain/a", 0), 0);
    assert_eq!(get_ex(&open(view, "plain/a"), 24), Ok(policy));

    std::fs::remove_dir_all(&host).unwrap();
}

#[test]
fn a_create_racing_the_policy_withdraws_it() {
    let (_guard, view) = crate::vfs::test_view();
    let host = view.join("data/fscrypt-tests");
    let _ = std::fs::remove_dir_all(&host);
    std::fs::create_dir_all(&host).unwrap();
    mkdir("raced");
    let dir = open(view, "raced");
    let policy = v1(1, 4, 0, 3);
    add_v1(&dir, 3);
    assert_eq!(call(&dir, SET_POLICY, &mut policy.clone(), &root()), 0);
    // What the race leaves before the re-check: the directory's policy
    // and a child that inherited it.
    create("raced/late");
    assert!(context(Host::Fd(open(view, "raced/late").as_raw_fd())).is_some());
    let names = entries(dir.as_raw_fd(), c".", true).unwrap();
    assert_eq!(names, [c"late".to_owned()]);
    withdraw(dir.as_raw_fd(), &names).unwrap();
    assert_eq!(get_ex(&dir, 24), Err(errno(errno::ENODATA)));
    assert_eq!(
        get_ex(&open(view, "raced/late"), 24),
        Err(errno(errno::ENODATA))
    );
    std::fs::remove_dir_all(&host).unwrap();
}

#[test]
fn adding_the_key_again_unlocks_and_removing_it_locks() {
    let (_guard, view) = crate::vfs::test_view();
    let host = view.join("data/fscrypt-tests");
    let _ = std::fs::remove_dir_all(&host);
    std::fs::create_dir_all(&host).unwrap();
    let raw = [0x3c; 32];
    let identifier = populate(view, "edir", &raw);
    let dir = open(view, "edir");
    let (user, other) = (identity(1000, 0), identity(1001, 0));
    add(&dir, &raw, &user).unwrap();
    add(&dir, &raw, &other).unwrap();
    // generic/580: the key stays while any user holds it.
    assert_eq!(remove(&dir, identifier, false, &root()), Ok(0x2));
    assert_eq!(remove(&dir, identifier, false, &user), Ok(0x2));
    assert_eq!(list("edir"), plain_names());
    assert_eq!(open_at("edir/file", 0), 0);
    assert_eq!(remove(&dir, identifier, false, &other), Ok(0));

    // generic/429: without the key, no-key names, and the plaintext
    // names are gone.
    let locked = list("edir");
    assert_ne!(locked, plain_names());
    for name in PLAIN {
        assert_eq!(kind(&format!("edir/{name}")), Err(errno(errno::ENOENT)));
    }
    // With it again, the plaintext names and contents.
    add(&dir, &raw, &user).unwrap();
    assert_eq!(list("edir"), plain_names());
    assert_eq!(std::fs::read(host.join("edir/file")).unwrap(), b"secret");
    assert_eq!(open_at("edir/file", 0), 0);
    assert_eq!(readlink("edir/link"), b"file");
    assert_eq!(
        kind(&format!("edir/{}", locked[0])),
        Err(errno(errno::ENOENT))
    );
    // The same no-key names when locked again.
    assert_eq!(remove(&dir, identifier, false, &user), Ok(0));
    assert_eq!(list("edir"), locked);
    std::fs::remove_dir_all(&host).unwrap();
}

#[test]
fn no_key_names_decode_only_to_their_entry() {
    let _guard = crate::vfs::test_view();
    let owner = owner().unwrap().unwrap();
    let context = [&[2u8, 1, 4, 0x2, 0, 0, 0, 0][..], &[1; 16], &[7; 16]].concat();
    let dir = c"/nonexistent";
    for plain in [&b"a"[..], b"name.with.dots", &[b'x'; 120], &[0xff; 3]] {
        let name = nokey(owner, &context, plain, NAME_MAX);
        assert_eq!(
            plaintext(owner, &context, dir, &name).unwrap().as_deref(),
            Some(plain)
        );
    }
    // Padding to 16 bytes (flags 0x2): a 33-byte name takes 48.
    assert_eq!(ciphertext(owner, &context, &[b'x'; 33], NAME_MAX).len(), 48);
    assert_eq!(
        ciphertext(owner, &context, &[b'x'; 250], NAME_MAX).len(),
        255
    );
    let other = [&context[..24], &[8; 16]].concat();
    assert_ne!(
        nokey(owner, &context, b"a", NAME_MAX),
        nokey(owner, &other, b"a", NAME_MAX)
    );
    // Not base64url, left-over bits, too short, a length between the
    // two forms, or a ciphertext that is not a name's.
    let short = base64url(&[0; NOKEY_HASH]);
    let between = base64url(&[0; NOKEY_HASH + NOKEY_BYTES + 1]);
    let mut slash = b"a/b".to_vec();
    slash.resize(16, 0);
    owner.cipher(&context[24..], &mut slash);
    let slash = base64url(&[&[0; NOKEY_HASH][..], &slash].concat());
    for name in [&b"a+b"[..], b"AB", &short, &between, &slash] {
        assert_eq!(plaintext(owner, &context, dir, name).unwrap(), None);
    }
    assert_eq!(base64url(b"\xfb\xff"), b"-_8");
    assert_eq!(base64url_decode(b"-_8").unwrap(), b"\xfb\xff");
    assert_eq!(base64url_decode(b"-_9"), None);
}
