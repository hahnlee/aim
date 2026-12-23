use super::*;
#[test]
fn retained_private_alias_survives_original_close_and_does_not_type_reused_slot() {
    use std::os::fd::IntoRawFd;
    let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let original = stream.into_raw_fd();
    let file = std::sync::Arc::new(Open {
        guest: "/fixture".into(),
        route: FuseRoute {
            session: "unused-registry-only".into(),
            relative: String::new(),
            uid: 0,
            gid: 0,
            allow_other: false,
            default_permissions: false,
            read_only: false,
        },
        node: 1,
        generation: 0,
        fh: 2,
        flags: 0,
        open_flags: 0,
        broker_owned: true,
        directory: false,
        offset: std::sync::Mutex::new(0),
    });
    let weak = std::sync::Arc::downgrade(&file);
    FILES.lock().unwrap().insert(original, file);
    let retained = get(original).unwrap();
    let alias = super::super::fdtab::hide(unsafe { libc::dup(original) });
    install_private_alias(alias, retained.clone()).unwrap();
    assert!(!super::super::fdtab::visible(alias));
    close(original);
    // An unrelated file takes the slot: dup2 closes the original and
    // installs it at once, so the number is never free for another
    // thread of the process to take and have replaced.
    let replacement = std::fs::File::open("/dev/null").unwrap();
    assert_eq!(
        unsafe { libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&replacement), original) },
        original
    );
    assert!(get(original).is_none());
    assert!(std::sync::Arc::ptr_eq(&get(alias).unwrap(), &retained));
    assert!(weak.upgrade().is_some());
    assert!(remove_private_alias(alias, &retained));
    assert!(get(alias).is_none());
    drop(retained);
    assert!(weak.upgrade().is_none());
    super::super::fdtab::unhide(alias);
    unsafe {
        libc::close(alias);
        if std::os::fd::AsRawFd::as_raw_fd(&replacement) != original {
            libc::close(original);
        }
    }
    drop(peer);
}
