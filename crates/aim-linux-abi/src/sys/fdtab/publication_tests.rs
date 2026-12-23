use super::*;
use std::{
    fs::File,
    io::Write,
    os::{
        fd::{AsFd, AsRawFd},
        unix::process::CommandExt,
    },
    process::{Command, Stdio},
};
struct Child(std::process::Child);
impl Drop for Child {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}
#[test]
fn exec_writer_carriers_follow_guest_cloexec_and_restore_failure_flags() {
    if isolated_kernel_test(
        "sys::fdtab::publication_tests::exec_writer_carriers_follow_guest_cloexec_and_restore_failure_flags",
    ) {
        return;
    }
    let (_view, root) = crate::vfs::test_view();
    install_storage_registrar().unwrap();
    let name = std::ffi::CString::new("/data/exec-writer-flags").unwrap();
    std::fs::write(root.join("data/exec-writer-flags"), b"writer").unwrap();
    let fd = super::super::fs::openat([
        crate::vfs::LINUX_AT_FDCWD as u64,
        name.as_ptr() as u64,
        2,
        0,
        0,
        0,
    ]) as i32;
    assert!(fd >= 0);
    let Some(Kind::Regular(owner)) = get(fd) else {
        panic!("regular owner missing")
    };
    let writer = owner.writer.as_ref().unwrap().descriptor().as_raw_fd();
    let original = unsafe { libc::fcntl(writer, libc::F_GETFD) };
    assert_ne!(original & libc::FD_CLOEXEC, 0);
    assert_eq!(
        super::super::fs::fcntl([fd as u64, 2, libc::FD_CLOEXEC as u64, 0, 0, 0]),
        0
    );
    assert!(
        regular_exec_text()
            .unwrap()
            .lines()
            .any(|line| line.starts_with(&format!("{fd}\t"))),
        "CLOEXEC regular owner missing from relaunch metadata"
    );
    let guard = prepare_regular_exec().unwrap();
    assert_eq!(
        unsafe { libc::fcntl(writer, libc::F_GETFD) } & libc::FD_CLOEXEC,
        0
    );
    drop(guard);
    assert_eq!(super::super::fs::fcntl([fd as u64, 2, 0, 0, 0, 0]), 0);
    let duplicate = super::super::fs::dup([fd as u64, 0, 0, 0, 0, 0]);
    assert!(duplicate >= 0);
    let guard = prepare_regular_exec().unwrap();
    assert_eq!(
        unsafe { libc::fcntl(writer, libc::F_GETFD) } & libc::FD_CLOEXEC,
        0
    );
    drop(guard);
    assert_eq!(unsafe { libc::fcntl(writer, libc::F_GETFD) }, original);
    let socket = super::super::net::socket([1, 1 | 0o2000000, 0, 0, 0, 0]);
    assert!(socket >= 0);
    let socket = socket as i32;
    assert!(
        socket_exec_text()
            .split(',')
            .any(|record| record.starts_with(&format!("{socket}:"))),
        "CLOEXEC socket receipt missing from relaunch metadata"
    );
    assert_eq!(super::super::fs::close([socket as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(
        super::super::fs::close([duplicate as u64, 0, 0, 0, 0, 0]),
        0
    );
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}
#[test]
#[ignore = "real child exercised by explicit_launcher_inventory_excludes_private_slots_and_pins_reused_fd"]
fn inherited_child() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    let extra = line.trim().parse::<i32>().unwrap();
    let private = File::open("/dev/null").unwrap();
    let private_fd = private.as_raw_fd();
    install_storage_registrar().unwrap();
    bootstrap(vec![0, 1, 2, extra], &[]).unwrap();
    assert!(visible(extra));
    assert!(!visible(private_fd));
    let mut bytes = [0; 32];
    assert_eq!(
        super::super::fs::read([private_fd as u64, bytes.as_mut_ptr() as u64, 1, 0, 0, 0]),
        -9
    );
    let duplicate = super::super::fs::dup([extra as u64, 0, 0, 0, 0, 0]);
    assert!(duplicate >= 0 && visible(duplicate as i32));
    let pin = pin_guest(extra).unwrap();
    assert!(!pin.socket_allowed());
    assert!(is_hidden(pin.descriptor().as_raw_fd()));
    assert!(!visible(pin.descriptor().as_raw_fd()));
    assert_eq!(super::super::fs::close([extra as u64, 0, 0, 0, 0, 0]), 0);
    assert!(!visible(extra));
    let replacement = File::open("/dev/zero").unwrap();
    assert_eq!(unsafe { libc::dup2(replacement.as_raw_fd(), extra) }, extra);
    assert_eq!(
        super::super::fs::read([extra as u64, bytes.as_mut_ptr() as u64, 1, 0, 0, 0]),
        -9
    );
    let n = unsafe {
        libc::read(
            pin.descriptor().as_raw_fd(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    assert_eq!(&bytes[..n as usize], b"actual inherited bytes");
    assert_eq!(
        super::super::fs::close([duplicate as u64, 0, 0, 0, 0, 0]),
        0
    );
    if replacement.as_raw_fd() != extra {
        unsafe {
            libc::close(extra);
        }
    }
}
#[test]
fn explicit_launcher_inventory_excludes_private_slots_and_pins_reused_fd() {
    let path = std::env::temp_dir().join(format!("aim-fd-receipt-{}", std::process::id()));
    std::fs::write(&path, b"actual inherited bytes").unwrap();
    let file = File::open(&path).unwrap();
    let fd = file.as_raw_fd();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "sys::fdtab::publication_tests::inherited_child",
            "--ignored",
            "--nocapture",
        ])
        .stdin(Stdio::piped());
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = Child(command.spawn().unwrap());
    writeln!(child.0.stdin.take().unwrap(), "{fd}").unwrap();
    assert!(child.0.wait().unwrap().success());
    std::fs::remove_file(path).unwrap();
}
#[test]
fn inherited_inventory_parser_rejects_ambiguous_descriptor_claims() {
    assert_eq!(parse_guest_fds("0,1,2,17").unwrap(), [0, 1, 2, 17]);
    for invalid in ["-1", "0,0", "0,,2", "2147483648", " 2", "2x"] {
        assert_eq!(parse_guest_fds(invalid).unwrap_err(), crate::errno::EBADF);
    }
}

#[test]
fn inherited_publication_reports_the_closed_slot_and_stage() {
    if isolated_kernel_test(
        "sys::fdtab::publication_tests::inherited_publication_reports_the_closed_slot_and_stage",
    ) {
        return;
    }
    use std::os::fd::IntoRawFd;
    let fd = File::open("/dev/null").unwrap().into_raw_fd();
    assert_eq!(unsafe { libc::close(fd) }, 0);
    let error = bootstrap(vec![fd], &[]).unwrap_err();
    assert_eq!(error.fd, fd);
    assert_eq!(error.stage, "validate");
    assert_eq!(error.errno, crate::errno::EBADF);
    assert_eq!(error.flags, -1);
    assert!(
        error
            .to_string()
            .contains(&format!("fd={fd} stage=validate errno=9"))
    );
}
