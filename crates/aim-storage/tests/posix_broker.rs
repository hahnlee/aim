//! Admission by an actual native controller of actual processes (#1189).
use aim_storage::{
    posix_broker::{Controller, OwnerConfig},
    posix_control::{Client, Frame, Operation, Owner},
    process_namespace::{self, ProcessIdentity},
};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::Arc,
    time::Duration,
};
#[test]
#[ignore = "controlled child of the admission tests"]
fn posix_broker_guest_child() {
    let controller = ProcessIdentity::running(std::os::unix::process::parent_id() as i32).unwrap();
    let mut lines = std::io::stdin().lock().lines();
    let client = Client::lookup(&lines.next().unwrap().unwrap()).unwrap();
    for line in lines {
        match line.unwrap().as_str() {
            "exec" => {
                use std::os::unix::process::CommandExt;
                // Read alone, so that no line after it is lost with the image.
                println!("GUEST 0 0");
                std::io::stdout().flush().unwrap();
                panic!("exec failed: {}", child_command().exec());
            }
            "attach" => {
                // What a guest claims to be is not read.
                let mut frame = Frame::new(Operation::Attach, 1);
                frame.guest_pid = 999999;
                let reply = client
                    .begin(frame)
                    .unwrap()
                    .wait_authenticated(Duration::from_secs(5), controller)
                    .unwrap();
                println!("GUEST {} {}", reply.errno, reply.guest_pid);
                std::io::stdout().flush().unwrap();
            }
            _ => break,
        }
    }
}
fn child_command() -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args([
        "--exact",
        "posix_broker_guest_child",
        "--ignored",
        "--nocapture",
    ]);
    command
}
struct Guest {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}
impl Guest {
    fn spawn(endpoint: &str) -> Self {
        let mut child = child_command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut guest = Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        };
        guest.say(endpoint);
        guest
    }
    fn owner(&self, guest_pid: i32) -> Owner {
        Owner {
            process: ProcessIdentity::running(self.child.id() as i32).unwrap(),
            guest_pid,
        }
    }
    fn say(&mut self, line: &str) {
        writeln!(self.input, "{line}").unwrap();
        self.input.flush().unwrap();
    }
    /// The errno and guest pid the controller answers.
    fn attach(&mut self) -> (i32, i32) {
        self.ask("attach")
    }
    fn ask(&mut self, line: &str) -> (i32, i32) {
        self.say(line);
        loop {
            let mut line = String::new();
            assert!(
                self.output.read_line(&mut line).unwrap() > 0,
                "guest unexpectedly exited"
            );
            if let Some(reply) = line.trim().strip_prefix("GUEST ") {
                let (errno, pid) = reply.split_once(' ').unwrap();
                return (errno.parse().unwrap(), pid.parse().unwrap());
            }
        }
    }
    fn quit(&mut self) {
        self.say("quit");
        assert!(self.child.wait().unwrap().success());
    }
}
impl Drop for Guest {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            self.child.kill().unwrap();
        }
        self.child.wait().unwrap();
    }
}
#[test]
fn explicit_shutdown_releases_endpoint_while_an_arc_is_retained() {
    let endpoint = format!("com.aim.posix-controller-restart.{}", std::process::id());
    let controller = Arc::new(Controller::start(endpoint.clone()).unwrap());
    let retained = controller.clone();
    let mut actor = Command::new("/bin/sleep").arg("20").spawn().unwrap();
    let owner = Owner {
        process: ProcessIdentity::running(actor.id() as i32).unwrap(),
        guest_pid: 41003,
    };
    controller.register_guest(owner).unwrap();
    actor.kill().unwrap();
    controller.shutdown().unwrap();
    assert!(!actor.wait().unwrap().success());
    retained.guest_exited(owner).unwrap();
    assert_eq!(
        retained.owner_config().unwrap_err().raw_os_error(),
        Some(libc::ESRCH)
    );
    Controller::start(endpoint).unwrap().shutdown().unwrap();
}
#[test]
fn controller_answers_each_guest_incarnation_with_its_own_pid() {
    let directory = aim_paths::scratch_dir("aim-posix-controller");
    let endpoint = format!("com.aim.posix-controller-test.{}", std::process::id());
    let controller = Controller::start(endpoint.clone()).unwrap();
    let locator = directory.join("controller-owner");
    controller.owner_config().unwrap().write(&locator).unwrap();
    let trusted = ProcessIdentity::running(std::process::id() as i32).unwrap();
    assert_eq!(
        OwnerConfig::read(&locator, trusted).unwrap().process,
        trusted
    );
    let forged = ProcessIdentity {
        start_microseconds: trusted.start_microseconds.wrapping_add(1),
        ..trusted
    };
    assert!(OwnerConfig::read(&locator, forged).is_err());
    let mut first = Guest::spawn(&endpoint);
    let mut second = Guest::spawn(&endpoint);
    assert_eq!(
        first.attach(),
        (libc::EPERM, 0),
        "a process nobody registered is not admitted"
    );
    let first_owner = first.owner(41001);
    let second_owner = second.owner(41002);
    controller.register_guest(first_owner).unwrap();
    controller.register_guest(second_owner).unwrap();
    controller.register_guest(first_owner).unwrap();
    assert_eq!(first.attach(), (0, 41001));
    assert_eq!(second.attach(), (0, 41002));
    first.ask("exec");
    first.say(&endpoint);
    assert_eq!(first.attach(), (0, 41001), "an exec keeps its owner");
    assert_eq!(first.owner(41001), first_owner);
    let refused = |process, guest_pid| {
        controller
            .register_guest(Owner { process, guest_pid })
            .unwrap_err()
            .raw_os_error()
    };
    let stale = ProcessIdentity {
        start_microseconds: first_owner.process.start_microseconds.wrapping_add(1),
        ..first_owner.process
    };
    assert_eq!(refused(stale, 41001), Some(libc::ESRCH));
    assert_eq!(refused(first_owner.process, 41003), Some(libc::EINVAL));
    assert_eq!(refused(trusted, 41001), Some(libc::EEXIST));
    first.quit();
    controller.guest_exited(first_owner).unwrap();
    controller
        .register_guest(Owner {
            process: trusted,
            guest_pid: 41001,
        })
        .unwrap();
    assert_eq!(second.attach(), (0, 41002));
    second.quit();
    controller.shutdown().unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn fork_attach_requires_native_parent_and_birth_bound_namespace_receipt() {
    fork_attach_in_namespace("child-new-mount");
}

#[test]
fn fork_attach_admits_a_child_in_its_parents_mount_namespace() {
    fork_attach_in_namespace("parent-current-mount");
}

fn fork_attach_in_namespace(child_namespace: &str) {
    let directory = aim_paths::scratch_dir("aim-posix-fork");
    let table = directory.join("native-identity");
    let endpoint = format!(
        "com.aim.posix-fork.{child_namespace}.{}",
        std::process::id()
    );
    let controller = Controller::start(endpoint.clone()).unwrap();
    let native = ProcessIdentity::running(std::process::id() as i32).unwrap();
    let init =
        process_namespace::InitRegistration::register(&table, native, "boot-native").unwrap();
    process_namespace::register_mount_namespace(&table, native, "parent-current-mount").unwrap();
    controller.bind_namespace(&table, &init).unwrap();
    let mut child = Guest::spawn(&endpoint);
    let actor = child.owner(child.child.id() as i32);
    process_namespace::register_mount_namespace(&table, actor.process, "parent-current-mount")
        .unwrap();
    assert_eq!(
        child.attach().0,
        libc::EPERM,
        "namespace receipt alone cannot admit a foreign parent"
    );
    controller
        .register_guest(Owner {
            process: native,
            guest_pid: 1,
        })
        .unwrap();
    process_namespace::retire_mount_namespace(&table, actor.process).unwrap();
    assert_eq!(
        child.attach().0,
        libc::EPERM,
        "no receipt cannot be guessed from ppid"
    );
    process_namespace::register_mount_namespace(&table, actor.process, child_namespace).unwrap();
    let forge = |start_seconds: u64, namespace: &str| {
        mount_fixture::overwrite(
            &table,
            actor.process.host_pid,
            format!(
                "AIMPROCNS1\t{}\t{start_seconds}\t{}\t{namespace}\n",
                actor.process.host_pid, actor.process.start_microseconds
            ),
        )
        .unwrap()
    };
    forge(actor.process.start_seconds + 1, "child-new-mount");
    assert_eq!(
        child.attach().0,
        libc::ESRCH,
        "a new mount namespace still needs the child's exact birth"
    );
    for namespace in ["", "../foreign", "bad\0namespace", "bad\nnamespace"] {
        forge(actor.process.start_seconds, namespace);
        assert_eq!(
            child.attach().0,
            libc::EPROTO,
            "a birth alone is not a valid mount namespace receipt"
        );
    }
    process_namespace::register_mount_namespace(&table, actor.process, child_namespace).unwrap();
    // clone(CLONE_NEWNS) keeps native lineage but gets a new filesystem view.
    assert_eq!(
        child.attach(),
        (0, actor.process.host_pid),
        "authoritative namespace mapping, no payload PID"
    );
    child.quit();
    controller.guest_exited(actor).unwrap();
    controller.shutdown().unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

#[cfg(test)]
mod mount_fixture {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../aim-storage/tests/support/mount_fixture.rs"
    ));
}
