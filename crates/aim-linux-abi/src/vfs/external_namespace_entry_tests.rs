use super::*;
use std::io::{BufRead, Write};
use std::process::{Command, Stdio};
const CHILD: &str = "vfs::external_namespace_entry_tests::external_entry_child";
#[test]
#[ignore = "actual child executed by explicit_external_entry_requires_live_authentic_owner"]
fn external_entry_child() {
    let mut input = std::io::stdin().lock();
    let mut line = String::new();
    input.read_line(&mut line).unwrap();
    let map = PathBuf::from(line.trim_end());
    let owner = enter_init_namespace(Some(&map), None).unwrap();
    let current =
        aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getpid() })
            .unwrap();
    assert_eq!(
        aim_storage::process_namespace::mount_namespace_of(
            &map.parent().unwrap().join("identity/by-pid"),
            current
        )
        .unwrap(),
        owner.id()
    );
    crate::sys::cred::init(
        crate::sys::cred::Identity::default(),
        Some(map.parent().unwrap().join("identity/by-pid")),
    );
    assert_eq!(
        crate::sys::posix_locks::start(Some(&map.parent().unwrap().join("posix-control-owner"))),
        Err(crate::errno::EPERM)
    );
    assert!(crate::sys::posix_locks::current().is_err());
    let table = map.parent().unwrap().join("identity/by-pid");
    let locator = map.parent().unwrap().join("posix-control-owner");
    let mut denied = crate::sys::cred::Identity::default();
    denied.uid = [2000; 4];
    denied.cap_eff = 0;
    crate::sys::cred::init(denied, Some(table.clone()));
    assert_eq!(
        crate::sys::posix_locks::start_external(Some(&locator)),
        Err(crate::errno::EPERM)
    );
    crate::sys::cred::init(crate::sys::cred::Identity::default(), Some(table.clone()));
    mount_fixture::overwrite(
        &table,
        current.host_pid,
        format!(
            "AIMPROCNS1\t{}\t{}\t{}\t{}\n",
            current.host_pid,
            current.start_seconds + 1,
            current.start_microseconds,
            owner.id()
        ),
    )
    .unwrap();
    assert_eq!(
        crate::sys::posix_locks::start_external(Some(&locator)),
        Err(crate::errno::ESRCH)
    );
    aim_storage::process_namespace::register_mount_namespace(&table, current, owner.id()).unwrap();
    aim_storage::process_namespace::retire_mount_namespace(&table, current).unwrap();
    assert_eq!(
        crate::sys::posix_locks::start_external(Some(&locator)),
        Err(crate::errno::ENOENT)
    );
    aim_storage::process_namespace::register_mount_namespace(&table, current, owner.id()).unwrap();
    aim_storage::process_identity::publish(&table, current.host_pid, "cap_effective\t0x200000\n")
        .unwrap();
    assert_eq!(
        crate::sys::posix_locks::start_external(Some(&locator)),
        Err(71)
    );
    // setns(CLONE_NEWNS) takes CAP_SYS_ADMIN and CAP_SYS_CHROOT.
    let mut privileged = crate::sys::cred::Identity::default();
    privileged.uid = [2000; 4];
    privileged.cap_eff = (1 << 21) | (1 << 18);
    crate::sys::cred::init(privileged, Some(table.clone()));
    aim_storage::process_namespace::register_mount_namespace(&table, current, "foreign-owner")
        .unwrap();
    assert_eq!(
        crate::sys::posix_locks::start_external(Some(&locator)),
        Err(crate::errno::EPERM)
    );
    aim_storage::process_namespace::register_mount_namespace(&table, current, owner.id()).unwrap();
    crate::sys::posix_locks::start_external(Some(&locator)).unwrap();
    let client = crate::sys::posix_locks::current().unwrap();
    assert_eq!(client.owner.guest_pid, current.host_pid);
    use std::os::fd::AsFd;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(map.parent().unwrap().join("actual-lock"))
        .unwrap();
    let lock = crate::sys::posix_locks::LinuxFlock {
        kind: 1,
        whence: 0,
        pad: 0,
        start: 0,
        len: 1,
        pid: 0,
        pad2: 0,
    };
    client.lock(file.as_fd(), 6, lock, || false).unwrap();

    println!("EXTERNAL_NAMESPACE_BOUND");
    std::io::stdout().flush().unwrap();
    line.clear();
    input.read_line(&mut line).unwrap();
    assert_eq!(line.trim_end(), "close-lock");
    client
        .close_inode(aim_storage::inode_lease::Identity::from_fd(file.as_fd()).unwrap())
        .unwrap();
    drop(file);
    let final_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(map.parent().unwrap().join("actual-lock"))
        .unwrap();
    client.lock(final_file.as_fd(), 6, lock, || false).unwrap();
    println!("EXTERNAL_FINAL_LOCK_HELD");
    std::io::stdout().flush().unwrap();
    line.clear();
    input.read_line(&mut line).unwrap();
    assert_eq!(line.trim_end(), "final-exit");
}
#[test]
#[ignore = "actual init target executed by explicit_external_entry_requires_live_authentic_owner"]
fn admission_target_child() {
    let mut input = std::io::stdin().lock();
    let mut line = String::new();
    input.read_line(&mut line).unwrap();
    let table = PathBuf::from(line.trim_end());
    let process =
        aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getpid() })
            .unwrap();
    let init =
        aim_storage::process_namespace::InitRegistration::register(&table, process, "actual-owner")
            .unwrap();
    aim_storage::process_namespace::register_mount_namespace(&table, process, "actual-owner")
        .unwrap();
    let holder = aim_paths::input(
        aim_paths::host_bin("aim-lock-holder"),
        "host/aim-lock-holder",
    )
    .unwrap();
    let controller =
        aim_storage::posix_broker::Controller::start(aim_storage::posix_broker::Config {
            endpoint: format!("dev.aim.external-admission.{}", process.host_pid),
            holder,
            startup_timeout: std::time::Duration::from_secs(5),
        })
        .unwrap();
    controller.bind_namespace(&table, &init).unwrap();
    controller
        .register_guest(aim_storage::posix_control::Owner {
            process,
            guest_pid: 1,
        })
        .unwrap();
    controller
        .owner_config()
        .unwrap()
        .write(
            &table
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("posix-control-owner"),
        )
        .unwrap();
    println!("ADMISSION_TARGET_READY");
    std::io::stdout().flush().unwrap();
    line.clear();
    input.read_line(&mut line).unwrap();
}
#[test]
fn explicit_external_entry_requires_live_authentic_owner() {
    if crate::sys::fdtab::isolated_kernel_test(
        "vfs::external_namespace_entry_tests::explicit_external_entry_requires_live_authentic_owner",
    ) {
        return;
    }
    // The admission target needs the lock holder; without it the test skips here.
    if aim_paths::input(
        aim_paths::host_bin("aim-lock-holder"),
        "host/aim-lock-holder",
    )
    .is_none()
    {
        return;
    }
    let root = std::env::temp_dir().join(format!("aim-external-namespace-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    struct Directory(PathBuf);
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _directory = Directory(root.clone());
    let table = root.join("identity/by-pid");
    std::fs::create_dir_all(&table).unwrap();
    std::fs::write(root.join("actual-lock"), b"native external lock").unwrap();
    let map = root.join("path-map");
    let base = format!("root\t/\t{}\n", root.display());
    std::fs::write(&map, &base).unwrap();
    let process =
        aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getpid() })
            .unwrap();
    let owner = aim_storage::mount_namespace::Namespace::open(&root, "actual-owner").unwrap();
    owner.initialize(&base).unwrap();
    aim_storage::process_namespace::InitRegistration::register(&table, process, owner.id())
        .unwrap();
    aim_storage::process_namespace::register_mount_namespace(&table, process, owner.id()).unwrap();
    assert!(enter_init_namespace(None, None).is_err());
    assert!(enter_init_namespace(Some(&map), Some(&root)).is_err());
    let init = std::fs::read(table.join("namespace-init")).unwrap();
    std::fs::write(table.join("namespace-init"), b"damaged").unwrap();
    assert!(enter_init_namespace(Some(&map), None).is_err());
    std::fs::write(table.join("namespace-init"), &init).unwrap();
    mount_fixture::overwrite(
        &table,
        process.host_pid,
        format!(
            "AIMPROCNS1\t{}\t{}\t{}\tactual-owner\n",
            process.host_pid,
            process.start_seconds + 1,
            process.start_microseconds
        ),
    )
    .unwrap();
    assert!(enter_init_namespace(Some(&map), None).is_err());
    aim_storage::process_namespace::register_mount_namespace(&table, process, owner.id()).unwrap();
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    let mut target = Child(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "vfs::external_namespace_entry_tests::admission_target_child",
                "--ignored",
                "--nocapture",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut target_input = target.0.stdin.take().unwrap();
    writeln!(target_input, "{}", table.display()).unwrap();
    let mut target_output = std::io::BufReader::new(target.0.stdout.take().unwrap());
    let mut ready = String::new();
    loop {
        ready.clear();
        assert!(target_output.read_line(&mut ready).unwrap() > 0);
        if ready.trim_end() == "ADMISSION_TARGET_READY" {
            break;
        }
    }
    let mut child = Child(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CHILD, "--ignored", "--nocapture"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = child.0.stdin.take().unwrap();
    writeln!(input, "{}", map.display()).unwrap();
    let mut output = std::io::BufReader::new(child.0.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(output.read_line(&mut line).unwrap() > 0);
        if line.trim_end() == "EXTERNAL_NAMESPACE_BOUND" {
            break;
        }
    }
    use std::os::fd::AsFd;
    enter_init_namespace(Some(&map), None).unwrap();
    crate::sys::cred::init(crate::sys::cred::Identity::default(), Some(table.clone()));
    crate::sys::posix_locks::start_external(Some(&root.join("posix-control-owner"))).unwrap();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join("actual-lock"))
        .unwrap();
    let client = crate::sys::posix_locks::current().unwrap();
    let query = crate::sys::posix_locks::LinuxFlock {
        kind: 1,
        whence: 0,
        pad: 0,
        start: 0,
        len: 1,
        pid: 0,
        pad2: 0,
    };
    let held = client.lock(file.as_fd(), 5, query, || false).unwrap();
    assert_eq!(held.kind, 1);
    assert_eq!(held.pid, child.0.id() as i32);
    writeln!(input, "close-lock").unwrap();
    loop {
        line.clear();
        assert!(output.read_line(&mut line).unwrap() > 0);
        if line.trim_end() == "EXTERNAL_FINAL_LOCK_HELD" {
            break;
        }
    }
    assert_eq!(
        client.lock(file.as_fd(), 5, query, || false).unwrap().kind,
        1
    );
    writeln!(input, "final-exit").unwrap();
    drop(input);
    assert!(child.0.wait().unwrap().success());
    assert_eq!(
        client.lock(file.as_fd(), 5, query, || false).unwrap().kind,
        2
    );
    // Admission retains the actual namespace independently of the target receipt.
    writeln!(target_input, "exit").unwrap();
    drop(target_input);
    assert!(target.0.wait().unwrap().success());
    assert!(enter_init_namespace(Some(&map), None).is_err());
    assert!(
        owner
            .read()
            .unwrap()
            .mounts
            .iter()
            .any(|mount| mount.guest == "/")
    );
}

#[cfg(test)]
mod mount_fixture {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../aim-storage/tests/support/mount_fixture.rs"
    ));
}
