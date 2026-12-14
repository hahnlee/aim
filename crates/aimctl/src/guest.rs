//! Programs run in the resident guest, and what its processes use.

use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::time::Duration;

use aim_service_aidl::android_content_pm_ipackagemanager as package;

use crate::spawn::Spec;
use crate::state::{Files, State};

/// The running guest: a program run through linux-run with its root,
/// filesystem view and binder, in its pid namespace.
pub struct Guest {
    pub linux_run: PathBuf,
    pub image: PathBuf,
    pub path_map: PathBuf,
    pub by_pid: PathBuf,
    pub environ: PathBuf,
    pub binder: String,
}

impl Guest {
    /// The guest of `state`, once guest-init has laid out its filesystem.
    pub fn of(files: &Files, state: &State) -> Option<Guest> {
        let guest = state.guest?;
        files.path_map().exists().then(|| Guest {
            linux_run: state.inputs.program("linux-run"),
            image: state.inputs.image.clone(),
            path_map: files.path_map(),
            by_pid: files.by_pid(),
            environ: files.environ(),
            binder: format!("dev.aim.guest-init.{guest}.binder"),
        })
    }

    /// `argv` (a guest program and its arguments) run in the guest with
    /// init's global environment, as adbd's shell inherits it; before
    /// init's first `export`, with linux-run's default one.
    pub fn command(&self, argv: &[&str]) -> Spec {
        let mut command = Spec::new(&self.linux_run);
        if let Ok(environ) = std::fs::read_to_string(&self.environ) {
            command.env = Some(
                environ
                    .lines()
                    .filter_map(|l| l.split_once('='))
                    .map(|(k, v)| (k.into(), v.into()))
                    .collect(),
            );
            command.arg("--inherit-env");
        }
        command
            .arg("--root")
            .arg(&self.image)
            .arg("--path-map")
            .arg(&self.path_map)
            .args(["--binder", &self.binder])
            .arg("--by-pid")
            .arg(&self.by_pid)
            .arg("--mount-namespace-from-init")
            .args(argv);
        command
    }

    /// Capture a command within its deadline and reap only its own child PID.
    pub fn output(&self, argv: &[&str], timeout: Duration) -> Result<(ExitStatus, String), String> {
        crate::output::run(&self.command(argv), timeout)
    }

    /// PackageManager defers user restrictions writes. Ask the running
    /// owner to persist them before guest-init takes Binder down.
    pub fn flush_package_restrictions(&self) -> Result<(), String> {
        let (_, boot) = self.output(
            &["/system/bin/getprop", "sys.boot_completed"],
            Duration::from_secs(1),
        )?;
        if boot.trim() != "1" {
            return Ok(());
        }
        let code = package::FLUSH_PACKAGE_RESTRICTIONS_AS_USER.to_string();
        let (_, out) = self.output(
            &["/system/bin/service", "call", "package", &code, "i32", "0"],
            Duration::from_secs(2),
        )?;
        // service can exit successfully even for a missing service or an exception.
        if !service_reply(&out, &["00000000"]) {
            return Err(format!("unexpected package reply: {}", out.trim()));
        }
        Ok(())
    }

    /// App launches require the system user to be unlocking: agent startup
    /// precedes package construction and CE storage preparation.
    pub fn booted(&self, app_host: bool) -> bool {
        if app_host {
            let code = aim_service_aidl::android_os_iusermanager::IS_USER_UNLOCKING_OR_UNLOCKED
                .to_string();
            return self
                .output(
                    &["/system/bin/service", "call", "user", &code, "i32", "0"],
                    Duration::from_secs(10),
                )
                .is_ok_and(|(status, out)| status.success() && unlocked_reply(&out));
        }
        self.output(
            &["/system/bin/getprop", "sys.boot_completed"],
            Duration::from_secs(10),
        )
        .is_ok_and(|(status, out)| status.success() && out.trim() == "1")
    }
}

fn unlocked_reply(output: &str) -> bool {
    service_reply(output, &["00000000", "00000001"])
}

/// `service call` prints the Parcel's exception code followed by the return value.
fn service_reply(output: &str, expected: &[&str]) -> bool {
    let Some(body) = output
        .trim()
        .strip_prefix("Result: Parcel(")
        .and_then(|body| body.strip_suffix(')'))
    else {
        return false;
    };
    let body = body.trim();
    let body = body.strip_prefix("0x00000000:").unwrap_or(body);
    let words = body.split_once('\'').map_or(body, |(words, _)| words);
    words.split_whitespace().eq(expected.iter().copied())
}

/// What the guest's processes use.
#[derive(Debug, Default, PartialEq)]
pub struct Usage {
    pub processes: usize,
    pub rss_kib: u64,
    /// Percent of one core, recently (`ps`'s `%cpu`).
    pub cpu: f64,
}

/// The guest's processes in `ps -o pid=,ppid=,rss=,%cpu=,command=` output:
/// guest-init (`guest`, which also hosts binder), its log daemon and the linux-run
/// processes on its filesystem view.
pub fn usage(ps: &str, guest: u32, path_map: &str) -> Usage {
    let needle = format!("--path-map {path_map}");
    let mut u = Usage::default();
    for line in ps.lines() {
        let mut fields = line.split_whitespace();
        let (Some(pid), Some(parent), Some(kib), Some(cpu), Some(program)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        let ours = pid.parse() == Ok(guest)
            || (parent.parse() == Ok(guest) && program.ends_with("/aim-logd"))
            || (program.ends_with("/linux-run") && line.contains(&needle));
        if !ours {
            continue;
        }
        u.processes += 1;
        u.rss_kib += kib.parse::<u64>().unwrap_or(0);
        u.cpu += cpu.parse::<f64>().unwrap_or(0.0);
    }
    u
}

/// [`usage`] of the running guest.
pub fn measure(files: &Files, guest: u32) -> Usage {
    let ps = Command::new("/bin/ps")
        .args(["-axww", "-o", "pid=,ppid=,rss=,%cpu=,command="])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    usage(&ps, guest, &files.path_map().to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_uses_resident_selection_and_authenticated_namespace_entry() {
        let root =
            std::env::temp_dir().join(format!("aimctl-selected-shell-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let files = Files::of(&root.join("data")).unwrap();
        std::fs::create_dir_all(files.path_map().parent().unwrap()).unwrap();
        std::fs::write(files.path_map(), b"fixture").unwrap();
        let selected = crate::inputs::Inputs {
            image: "/selected-image".into(),
            host_runtime: "/selected-runtime".into(),
            userdata: "/selected-templates".into(),
            binder_trace: None,
            private_logd: None,
            adb_port: None,
        };
        let original = State {
            pid: 1,
            guest: Some(42),
            mode: crate::args::DisplayMode::Device,
            started: 0,
            inputs: selected,
        };
        let stored = State::parse(&original.to_text()).unwrap();
        let guest = Guest::of(&files, &stored).unwrap();
        let command = guest.command(&["/system/bin/getprop", "sys.boot_completed"]);
        assert_eq!(
            command.program,
            std::path::Path::new("/selected-runtime/linux-run")
        );
        let args = command
            .args
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>();
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--root", "/selected-image"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--binder", "dev.aim.guest-init.42.binder"])
        );
        assert!(args.iter().any(|arg| arg == "--mount-namespace-from-init"));
        std::fs::remove_dir_all(root).unwrap();
    }

    fn with_guest(name: &str, test: impl FnOnce(&Guest)) {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("aimctl-{name}-{}", std::process::id()));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }
        std::fs::create_dir(&root).unwrap();
        let _cleanup = Cleanup(root.clone());
        let executable = root.join("linux-run");
        std::fs::write(&executable, "").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let guest = Guest {
            linux_run: executable,
            image: root.clone(),
            path_map: root.join("path-map"),
            by_pid: root.join("by-pid"),
            environ: root.join("environment"),
            binder: "fixture".into(),
        };
        test(&guest);
    }

    #[test]
    fn flush_only_after_boot_and_check_the_binder_reply() {
        with_guest("flush", |guest| {
            let code = package::FLUSH_PACKAGE_RESTRICTIONS_AS_USER;
            let flush = |boot: &str, reply: &str| {
                std::fs::write(
                    &guest.linux_run,
                    format!(
                        r#"#!/bin/sh
case "$*" in
  *'/system/bin/getprop sys.boot_completed') echo "{boot}" ;;
  *'/system/bin/service call package {code} i32 0') echo "{reply}" ;;
  *) exit 1 ;;
esac
"#
                    ),
                )
                .unwrap();
                guest.flush_package_restrictions()
            };
            flush("", "unexpected call").unwrap();
            flush("1", "Result: Parcel(  00000000   '....')").unwrap();
            assert!(flush("1", "Service package does not exist").is_err());
            assert!(flush("1", "Result: Parcel(ffffffff 00000000)").is_err());
            assert!(flush("1", "Result: Parcel(bad 00000000)").is_err());
        });
    }

    #[test]
    fn app_host_readiness_waits_for_the_user_unlocking() {
        with_guest("user-ready", |guest| {
            let executable = &guest.linux_run;
            let code = aim_service_aidl::android_os_iusermanager::IS_USER_UNLOCKING_OR_UNLOCKED;
            let script = |unlocked: bool| {
                format!(
                    "#!/bin/sh\ncase \"$*\" in\n*init.svc.aim-app-host-agent) echo running ;;\n*sys.boot_completed) echo 1 ;;\n*'/system/bin/service call user {code} i32 0') echo \"Result: Parcel(00000000 {:08x}   '........')\" ;;\n*) exit 1 ;;\nesac\n",
                    i32::from(unlocked)
                )
            };
            std::fs::write(executable, script(false)).unwrap();
            assert!(guest.booted(false));
            assert!(!guest.booted(true), "agent running is not user readiness");
            std::fs::write(executable, script(true)).unwrap();
            assert!(guest.booted(true));
        });
    }

    #[test]
    fn unlocking_requires_a_successful_boolean_service_reply() {
        assert!(unlocked_reply(
            "Result: Parcel(00000000 00000001   '........')\n"
        ));
        assert!(unlocked_reply(
            "Result: Parcel(\n  0x00000000: 00000000 00000001 '........'\n)"
        ));
        for output in [
            "",
            "running",
            "Result: Parcel(00000000 00000000 '........')",
            "Result: Parcel(ffffffff 00000001 '........')",
            "Result: Parcel(00000000)",
            "Result: Parcel(00000000 00000001 00000001)",
        ] {
            assert!(!unlocked_reply(output), "{output}");
        }
    }

    #[test]
    fn processes_of_one_guest() {
        let ps = "\
  101 100  2048   1.5 /t/release/guest-init --image /i --data /d --run
  102 101 10240  20.0 /t/release/linux-run --root /i --path-map /d/run/path-map /system/bin/logd
  103 102 20480   0.5 /t/release/linux-run --path-map /d/run/path-map --fork-child 3,4
  104 99 40960   9.0 /t/release/linux-run --root /i --path-map /other/run/path-map /system/bin/logd
  106 101  1024   2.5 /t/release/aim-logd --inherited /d/run/identity/by-pid
  107  99  2048   3.5 /t/release/aim-logd --inherited /other/run/identity/by-pid
  105 100   512   0.0 /bin/zsh -c linux-run --path-map /d/run/path-map
";
        assert_eq!(
            usage(ps, 101, "/d/run/path-map"),
            Usage {
                processes: 4,
                rss_kib: 33792,
                cpu: 24.5
            }
        );
        assert_eq!(usage("", 1, "/d"), Usage::default());
    }
}
