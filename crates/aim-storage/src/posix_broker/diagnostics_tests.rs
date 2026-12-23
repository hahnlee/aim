use super::*;
use std::{
    ffi::CString,
    fs::File,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};
struct Stderr {
    saved: OwnedFd,
    capture: File,
}
impl Stderr {
    fn capture(path: &std::path::Path) -> Self {
        let capture = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap();
        let saved = unsafe { libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 3) };
        assert!(saved >= 0);
        assert_eq!(unsafe { libc::dup2(capture.as_raw_fd(), 2) }, 2);
        Self {
            saved: unsafe { OwnedFd::from_raw_fd(saved) },
            capture,
        }
    }
    fn text(&self) -> String {
        use std::os::unix::fs::FileExt;
        let mut bytes = vec![0; self.capture.metadata().unwrap().len() as usize];
        self.capture.read_exact_at(&mut bytes, 0).unwrap();
        String::from_utf8(bytes).unwrap()
    }
}
impl Drop for Stderr {
    fn drop(&mut self) {
        assert_eq!(unsafe { libc::dup2(self.saved.as_raw_fd(), 2) }, 2);
    }
}
struct Actions(libc::posix_spawn_file_actions_t);
impl Drop for Actions {
    fn drop(&mut self) {
        assert_eq!(
            unsafe { libc::posix_spawn_file_actions_destroy(&mut self.0) },
            0
        );
    }
}
#[test]
fn native_spawn_file_action_failure_preserves_errno_and_stage() {
    const MARKER: &str = "posix-native-spawn-diagnostics-fixture";
    if !std::env::args().any(|arg| arg == MARKER) {
        let output=Command::new(std::env::current_exe().unwrap()).args(["--exact","posix_broker::diagnostics_tests::native_spawn_file_action_failure_preserves_errno_and_stage","--skip",MARKER,"--nocapture"]).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .contains("NATIVE_SPAWN_DIAGNOSTICS_EXECUTED")
        );
        return;
    }
    let actual = ProcessIdentity::running(std::process::id() as i32).unwrap();
    let root = std::env::temp_dir().join(format!(
        "aim-posix-spawn-diag-{}-{}",
        actual.host_pid, actual.start_microseconds
    ));
    std::fs::create_dir(&root).unwrap();
    let capture = Stderr::capture(&root.join("stderr"));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(root.join("source"))
        .unwrap();
    let raw = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 128) };
    assert!(raw >= 128);
    let source = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut actions = Actions(unsafe { std::mem::zeroed() });
    assert_eq!(
        unsafe { libc::posix_spawn_file_actions_init(&mut actions.0) },
        0
    );
    assert_eq!(
        unsafe { libc::posix_spawn_file_actions_adddup2(&mut actions.0, raw, 2) },
        0
    );
    drop(source);
    assert_eq!(unsafe { libc::fcntl(raw, libc::F_GETFD) }, -1);
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
    let executable = CString::new("/usr/bin/true").unwrap();
    let arguments = [
        executable.as_ptr() as *mut libc::c_char,
        std::ptr::null_mut(),
    ];
    let environment = [std::ptr::null_mut()];
    let mut pid = 0;
    let returned = unsafe {
        libc::posix_spawn(
            &mut pid,
            executable.as_ptr(),
            &actions.0,
            std::ptr::null(),
            arguments.as_ptr(),
            environment.as_ptr(),
        )
    };
    if returned == 0 {
        assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
    }
    assert_eq!(
        returned,
        libc::EBADF,
        "actual invalid owned file action must fail before execution"
    );
    drop(actions);
    let config = Config {
        endpoint: "unused-native-spawn-diagnostics".into(),
        holder: PathBuf::from("/usr/bin/true"),
        startup_timeout: Duration::from_secs(1),
    };
    let owner = Owner {
        process: actual,
        guest_pid: 1,
    };
    let failure = error(returned);
    let kind = failure.kind();
    let message = failure.to_string();
    let preserved = spawn_failure(&config, owner.process, actual, failure);
    assert_eq!(preserved.raw_os_error(), Some(libc::EBADF));
    assert_eq!(preserved.kind(), kind);
    assert_eq!(preserved.to_string(), message);
    let text = capture.text();
    let prefix = format!(
        "[posix-owner] stage=holder-command-spawn controller_pid={} ",
        actual.host_pid
    );
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with(&prefix))
            .count(),
        1,
        "{text}"
    );
    assert!(text.contains("host_errno=Some(9)"), "{text}");
    assert!(text.contains(&format!("actor={actual:?}")), "{text}");
    for fd in 0..3 {
        assert_eq!(
            text.lines()
                .filter(|line| line.contains("stage=holder-command-spawn-stdio ")
                    && line.contains(&format!(" fd={fd} ")))
                .count(),
            1,
            "{text}"
        );
    }
    assert!(
        text.contains("stdin=inherit stdout=inherit stderr=inherit"),
        "{text}"
    );
    // fd2 is our capture alias here, not an unowned inherited descriptor.
    assert_eq!(unsafe { libc::close(2) }, 0);
    let closed = std::panic::catch_unwind(|| {
        spawn_failure(&config, owner.process, actual, error(returned))
    })
    .unwrap();
    assert_eq!(closed.raw_os_error(), Some(libc::EBADF));
    assert_eq!(closed.to_string(), message);
    drop(capture);
    drop(file);
    std::fs::remove_dir_all(root).unwrap();
    println!("NATIVE_SPAWN_DIAGNOSTICS_EXECUTED");
}
