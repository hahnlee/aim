use super::*;
use std::{
    io::{Read, Write},
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    process::{Command, Stdio},
};
fn fields() -> Vec<String> {
    std::env::args()
        .find_map(|arg| arg.strip_prefix("PREBOUND_NAMESPACE=").map(str::to_owned))
        .expect("authenticated fixture arguments")
        .split('|')
        .map(str::to_owned)
        .collect()
}
#[test]
#[ignore = "owned suspended child resumed after its publishing parent exits"]
fn published_child() {
    let fields = fields();
    let map = PathBuf::from(&fields[1]);
    crate::vfs::inherit_fork_namespace(Some(&map)).unwrap();
    crate::vfs::init(std::path::Path::new(&fields[2]), Some(&map)).unwrap();
    assert_eq!(
        crate::vfs::mount_namespace_id().as_deref(),
        Some("prebound-child")
    );
    // Written whole and renamed into place: the test waits for the
    // marker to exist and then reads it.
    let output = PathBuf::from(&fields[3]);
    let partial = output.with_extension("partial");
    std::fs::write(&partial, b"ACTUAL_PARENT_EXIT_CHILD_EXECUTED").unwrap();
    std::fs::rename(&partial, &output).unwrap();
}
#[test]
#[ignore = "physical parent publishes actual suspended child namespace then exits"]
fn publishing_parent() {
    let fields = fields();
    let marker = std::env::args()
        .find(|arg| arg.starts_with("PREBOUND_NAMESPACE="))
        .unwrap();
    let exe = CString::new(std::env::current_exe().unwrap().as_os_str().as_bytes()).unwrap();
    let args = [
        exe.clone(),
        CString::new("--exact").unwrap(),
        CString::new("sys::fork::spawn::namespace_receipt_tests::published_child").unwrap(),
        CString::new("--ignored").unwrap(),
        CString::new("--nocapture").unwrap(),
        CString::new("--skip").unwrap(),
        CString::new(marker).unwrap(),
    ];
    let mut argv = args.iter().map(|arg| arg.as_ptr()).collect::<Vec<_>>();
    argv.push(std::ptr::null());
    let port = new_port().unwrap();
    let pid = spawn_program_suspended(&exe, &argv, &[], port, true, &[]).unwrap();
    let process = aim_storage::process_namespace::ProcessIdentity::running(pid).unwrap();
    aim_storage::process_namespace::register_mount_namespace(
        std::path::Path::new(&fields[0]),
        process,
        "prebound-child",
    )
    .unwrap();
    println!("SUSPENDED_CHILD:{pid}");
    std::io::stdout().flush().unwrap();
    unsafe {
        mach_port_deallocate(task(), port);
        mach_port_mod_refs(task(), port, MACH_PORT_RIGHT_RECEIVE, -1);
    }
}
#[test]
fn published_receipt_survives_actual_parent_exit_before_child_resume() {
    if fdtab::isolated_kernel_test(
        "sys::fork::spawn::namespace_receipt_tests::published_receipt_survives_actual_parent_exit_before_child_resume",
    ) {
        return;
    }
    let root = std::env::temp_dir().join(format!("aim-prebound-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let image = root.join("image");
    let runtime = root.join("run");
    let table = runtime.join("identity/by-pid");
    std::fs::create_dir_all(&image).unwrap();
    std::fs::create_dir_all(&table).unwrap();
    let map = runtime.join("path-map");
    let text = format!("root\t/\t{}\n", image.display());
    std::fs::write(&map, &text).unwrap();
    let namespace =
        aim_storage::mount_namespace::Namespace::open(&runtime, "prebound-child").unwrap();
    namespace.initialize(&text).unwrap();
    let actual =
        aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getpid() })
            .unwrap();
    aim_storage::process_namespace::InitRegistration::register(&table, actual, namespace.id())
        .unwrap();
    // As in guest-init, the namespace owner must create the mount
    // table before the short-lived parent publishes its child.
    aim_storage::process_namespace::register_mount_namespace(&table, actual, namespace.id())
        .unwrap();
    let output = root.join("executed");
    let marker = format!(
        "PREBOUND_NAMESPACE={}|{}|{}|{}",
        table.display(),
        map.display(),
        image.display(),
        output.display()
    );
    let parent = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "sys::fork::spawn::namespace_receipt_tests::publishing_parent",
            "--ignored",
            "--nocapture",
            "--skip",
            &marker,
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    struct Parent(std::process::Child);
    impl Drop for Parent {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    let mut parent = Parent(parent);
    let mut text = String::new();
    parent
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert!(parent.0.wait().unwrap().success());
    let pid = text
        .lines()
        .find_map(|line| line.strip_prefix("SUSPENDED_CHILD:"))
        .unwrap()
        .parse::<i32>()
        .unwrap();
    struct Owned(aim_storage::process_namespace::ProcessIdentity);
    impl Drop for Owned {
        fn drop(&mut self) {
            if self.0.is_live() {
                unsafe {
                    libc::kill(self.0.host_pid, libc::SIGKILL);
                }
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while self.0.is_live() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
    let child = Owned(aim_storage::process_namespace::ProcessIdentity::running(pid).unwrap());
    assert!(!output.exists());
    assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !output.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "prebound child did not resume after parent exit"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        std::fs::read(&output).unwrap(),
        b"ACTUAL_PARENT_EXIT_CHILD_EXECUTED"
    );
    drop(child);
    std::fs::remove_dir_all(root).unwrap();
}
