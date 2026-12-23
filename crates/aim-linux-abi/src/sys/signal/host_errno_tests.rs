use super::HostErrno;
use std::sync::atomic::{AtomicU32, Ordering};

static SIGNALS: AtomicU32 = AtomicU32::new(0);

#[test]
fn signal_handler_preserves_interrupted_host_errno() {
    const CHILD: &str = "__isolated_host_errno_fork";
    if !std::env::args().any(|argument| argument == CHILD) {
        use std::os::unix::process::CommandExt;
        struct ChildGroup(std::process::Child);
        impl Drop for ChildGroup {
            fn drop(&mut self) {
                if self.0.try_wait().ok().flatten().is_none() {
                    unsafe {
                        libc::killpg(self.0.id() as i32, libc::SIGKILL);
                    }
                    let _ = self.0.wait();
                }
            }
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sys::signal::host_errno_tests::signal_handler_preserves_interrupted_host_errno",
                "--skip",
                CHILD,
                "--nocapture",
            ])
            .process_group(0)
            .spawn()
            .unwrap();
        let mut child = ChildGroup(child);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(status.success(), "isolated raw-fork fixture: {status}");
                break;
            }
            if std::time::Instant::now() >= deadline {
                unsafe {
                    libc::killpg(child.0.id() as i32, libc::SIGKILL);
                }
                child.0.wait().unwrap();
                panic!("isolated raw-fork fixture exceeded ten seconds");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        return;
    }
    extern "C" fn handler(_: i32) {
        let _errno = HostErrno::save();
        unsafe {
            libc::close(-1);
        }
        SIGNALS.fetch_add(1, Ordering::Relaxed);
    }
    // Signal dispositions stay isolated from the parallel test harness.
    let child = unsafe { libc::fork() };
    assert!(child >= 0);
    if child == 0 {
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut()) != 0 {
                libc::_exit(2);
            }
            let result = libc::open(c"/dev/null/not-a-directory".as_ptr(), libc::O_RDONLY);
            let error = *libc::__error();
            if result != -1 || error != libc::ENOTDIR {
                libc::_exit(3);
            }
            if libc::kill(libc::getpid(), libc::SIGUSR1) != 0 || *libc::__error() != error {
                libc::_exit(4);
            }
            let fd = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
            if fd < 0 {
                libc::_exit(5);
            }
            *libc::__error() = libc::EINTR;
            if libc::kill(libc::getpid(), libc::SIGUSR1) != 0 || *libc::__error() != libc::EINTR {
                libc::_exit(6);
            }
            libc::close(fd);
            if SIGNALS.load(Ordering::Relaxed) != 2 {
                libc::_exit(7);
            }
            libc::_exit(0);
        }
    }
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    assert!(libc::WIFEXITED(status));
    assert_eq!(libc::WEXITSTATUS(status), 0);
}
