use super::*;
use crate::process_namespace::register_mount_namespace;
use std::{
    os::unix::fs::PermissionsExt,
    process::{Child, Command},
};

struct Fixture(PathBuf, Child);
impl Drop for Fixture {
    fn drop(&mut self) {
        if self.1.try_wait().unwrap().is_none() {
            self.1.kill().unwrap();
        }
        self.1.wait().unwrap();
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
#[test]
fn standalone_admits_only_root_and_authenticated_descendants_across_mount_namespaces() {
    for child_namespace in ["parent", "other"] {
        standalone_fork_admission(child_namespace);
    }
}
fn standalone_fork_admission(child_namespace: &str) {
    let root = ProcessIdentity::running(std::process::id() as i32).unwrap();
    let child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    let actor = ProcessIdentity::running(child.id() as i32).unwrap();
    let table = std::env::temp_dir().join(format!("aim-posix-admit-{}", actor.host_pid));
    std::fs::create_dir(&table).unwrap();
    let fixture = Fixture(table.clone(), child);
    register_mount_namespace(&table, root, "parent").unwrap();
    register_mount_namespace(&table, actor, "parent").unwrap();
    let controller = Controller::start(format!(
        "com.aim.posix-admit.{child_namespace}.{}",
        root.host_pid
    ))
    .unwrap();
    controller.bind_standalone(&table, root).unwrap();
    assert_eq!(
        controller
            .state
            .external_namespace(actor)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EPERM)
    );
    assert_eq!(
        controller
            .state
            .admit_fork(actor)
            .err()
            .unwrap()
            .raw_os_error(),
        Some(libc::EPERM)
    );
    let initial = controller.state.admit_fork(root).unwrap();
    assert_eq!(initial.guest_pid, root.host_pid);
    let foreign = ProcessIdentity::running(unsafe { libc::getppid() }).unwrap();
    register_mount_namespace(&table, foreign, "parent").unwrap();
    assert_eq!(
        controller
            .state
            .admit_fork(foreign)
            .err()
            .unwrap()
            .raw_os_error(),
        Some(libc::EPERM)
    );
    let forged = ProcessIdentity {
        start_seconds: actor.start_seconds + 1,
        ..actor
    };
    assert_eq!(
        controller
            .state
            .admit_fork(forged)
            .err()
            .unwrap()
            .raw_os_error(),
        Some(libc::ESRCH)
    );
    super::mount_fixture::overwrite(
        &table,
        actor.host_pid,
        format!(
            "AIMPROCNS1\t{}\t{}\t{}\tother\n",
            forged.host_pid, forged.start_seconds, forged.start_microseconds
        ),
    )
    .unwrap();
    assert_eq!(
        controller
            .state
            .admit_fork(actor)
            .err()
            .unwrap()
            .raw_os_error(),
        Some(libc::ESRCH)
    );
    assert_eq!(controller.state.owners.lock().unwrap().len(), 1);
    for invalid in ["", "../foreign", "bad\0namespace", "bad\nnamespace"] {
        super::mount_fixture::overwrite(
            &table,
            actor.host_pid,
            format!(
                "AIMPROCNS1\t{}\t{}\t{}\t{invalid}\n",
                actor.host_pid, actor.start_seconds, actor.start_microseconds
            ),
        )
        .unwrap();
        assert_eq!(
            controller
                .state
                .admit_fork(actor)
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::EPROTO)
        );
    }
    assert_eq!(controller.state.owners.lock().unwrap().len(), 1);
    register_mount_namespace(&table, actor, child_namespace).unwrap();
    let admitted = controller.state.admit_fork(actor).unwrap();
    assert_eq!(
        admitted,
        Owner {
            process: actor,
            guest_pid: actor.host_pid
        }
    );
    assert!(!table.join("namespace-init").exists());
    let locator = table.join("posix-control-owner");
    controller.owner_config().unwrap().write(&locator).unwrap();
    assert_eq!(
        OwnerConfig::read_standalone(&locator).unwrap().process,
        root
    );
    std::fs::set_permissions(&locator, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        OwnerConfig::read_standalone(&locator)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EPERM)
    );
    controller.shutdown().unwrap();
    drop(fixture);
}
