//! `guest-init --image <derived-root> --data <writable-root> --dry-run|--run
//! [--only svc1,svc2] [--exclude svc1,svc2] [--runtime DIR] [--linux-run PATH]
//! [--gpu DIR | --gpu-daemon DIR] [--vulkan DIR] [--display SOCKET] [--trace]
//! [--binder-trace FILE [--binder-capture DESCRIPTOR#CODE,...]]
//! [--binder-shadow SERVICES --binder-shadow-log FILE] [--timeout SECS] [--androidboot KEY=VALUE]... [--quiet] [--userdata DIR] [--package-constructor-capture DIR]
//! [--ce-keychain FILE] [--image-logd PATH] [--android-logd | --private-logd PATH]`
//!
//! Development entry point for aimd's init role. With `--run`, the data
//! directory's persistent content lives in a case-sensitive disk image
//! beside it (`<data>.asif`), created on first use (a copy of a template
//! in the `userdata` node's output `--userdata DIR`, where there is one),
//! attached hidden at `<data>` for the boot and detached when it stops
//! (docs/storage.md). `--androidboot` adds an entry to the device's
//! bootconfig (`hardware=aim`) or replaces the one of its key. A reboot
//! (`sys.powerctl` `reboot,...`) boots again in the same process.
//! `--package-constructor-capture` captures the initial construction only;
//! automatic reboots consume the option and preserve its immutable output.
//! `--ce-keychain` keeps the users' CE secrets in that keychain file, made
//! if missing, instead of the Mac user's keychain: a throwaway data
//! directory's (`aim_storage::data::keychain_of`, ADR 0016).

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use aim_guest_init::{Boot, BootOptions, RunMode, boot};

fn usage() -> ! {
    eprintln!(
        "usage: guest-init --image DIR --data DIR (--dry-run | --run) [--only a,b] [--exclude a,b] [--runtime DIR]\n\
         \x20                 [--linux-run PATH] [--gpu DIR | --gpu-daemon DIR] [--vulkan DIR] [--display SOCKET] [--trace]\n\
         \x20                 [--binder-trace FILE [--binder-capture DESCRIPTOR#CODE,...]] [--binder-shadow a,b --binder-shadow-log FILE]\n\
         \x20                 [--timeout SECS] [--androidboot KEY=VALUE]... [--quiet] [--userdata DIR] [--package-constructor-capture DIR]\n\
         \x20                 [--ce-keychain FILE] [--image-logd PATH] [--android-logd | --private-logd PATH]\n\
         \x20 --package-constructor-capture DIR captures the initial construction once; automatic reboots preserve the output and omit this option."
    );
    std::process::exit(2);
}

extern "C" fn stop(_: libc::c_int) {
    boot::request_stop();
}

/// Remove only option/value pairs identified by the initial CLI parser.
fn reboot_arguments(args: impl IntoIterator<Item = OsString>, captures: &[usize]) -> Vec<OsString> {
    args.into_iter()
        .enumerate()
        .filter(|(index, _)| {
            !captures
                .iter()
                .any(|&capture| *index == capture || *index == capture + 1)
        })
        .map(|(_, argument)| argument)
        .collect()
}

fn main() {
    // SIGINT, SIGTERM and SIGHUP (the terminal it runs in gone) stop the
    // services before exiting, as a timeout does. They are unblocked too:
    // a signal mask survives exec, and a launcher's blocked one would keep
    // them from ever arriving (#2704).
    // SAFETY: a local signal set; the handler only stores to an atomic.
    unsafe {
        let mut set: libc::sigset_t = 0;
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::signal(
                signal,
                stop as extern "C" fn(libc::c_int) as libc::sighandler_t,
            );
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
    let mut args = std::env::args().skip(1);
    let argument_count = args.len();
    let mut capture_arguments = Vec::new();
    let (mut image, mut data, mut mode) = (None, None, None);
    let mut runtime = None;
    let mut only = None;
    let mut exclude = BTreeSet::new();
    let mut linux_run = None;
    let mut gpu_daemon = None;
    let (mut gpu, mut vulkan, mut display) = (None, None, None);
    let mut trace = false;
    let mut binder_trace = None;
    let mut binder_capture = Vec::new();
    let (mut binder_shadow, mut binder_shadow_log) = (None, None);
    let mut timeout = None;
    let mut androidboot = Vec::new();
    let mut quiet = false;
    let mut userdata = None;
    let mut private_logd = None;
    let mut image_logd = None;
    let mut android_logd = false;
    let mut ce_keychain = None;
    let mut package_constructor_capture = None;
    while let Some(arg) = args.next() {
        let option_index = argument_count - args.len() - 1;
        let mut value = || args.next().unwrap_or_else(|| usage());
        match arg.as_str() {
            "--image-logd" => image_logd = Some(PathBuf::from(value())),
            "--android-logd" => android_logd = true,
            "--private-logd" => private_logd = Some(PathBuf::from(value())),
            "--image" => image = Some(PathBuf::from(value())),
            "--data" => data = Some(PathBuf::from(value())),
            "--runtime" => runtime = Some(PathBuf::from(value())),
            "--dry-run" => mode = Some(RunMode::DryRun),
            "--run" => mode = Some(RunMode::Run),
            "--only" => {
                only = Some(
                    value()
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect::<BTreeSet<_>>(),
                )
            }
            "--exclude" => exclude.extend(
                value()
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            ),
            "--linux-run" => linux_run = Some(PathBuf::from(value())),
            "--gpu" => gpu = Some(PathBuf::from(value())),
            "--gpu-daemon" => gpu_daemon = Some(PathBuf::from(value())),
            "--vulkan" => vulkan = Some(PathBuf::from(value())),
            "--display" => display = Some(PathBuf::from(value())),
            "--trace" => trace = true,
            "--binder-trace" => binder_trace = Some(PathBuf::from(value())),
            "--binder-capture" => {
                for entry in value().split(',').filter(|s| !s.is_empty()) {
                    let (descriptor, code) = entry.rsplit_once('#').unwrap_or_else(|| usage());
                    binder_capture.push((
                        descriptor.to_string(),
                        code.parse().unwrap_or_else(|_| usage()),
                    ));
                }
            }
            "--binder-shadow" => {
                binder_shadow = Some(
                    value()
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect::<Vec<_>>(),
                )
            }
            "--binder-shadow-log" => binder_shadow_log = Some(PathBuf::from(value())),
            "--quiet" => quiet = true,
            "--userdata" => userdata = Some(PathBuf::from(value())),
            "--ce-keychain" => ce_keychain = Some(PathBuf::from(value())),
            "--package-constructor-capture" => {
                package_constructor_capture = Some(PathBuf::from(value()));
                capture_arguments.push(option_index);
            }
            "--timeout" => {
                timeout = Some(Duration::from_secs_f64(
                    value().parse().unwrap_or_else(|_| usage()),
                ))
            }
            "--androidboot" => {
                let entry = value();
                let (k, v) = entry.split_once('=').unwrap_or_else(|| usage());
                androidboot.push((k.to_string(), v.to_string()));
            }
            _ => usage(),
        }
    }
    let (Some(image), Some(data), Some(mode)) = (image, data, mode) else {
        usage()
    };
    let mut options = BootOptions::new(image, data, mode);
    options.runtime = runtime;
    options.only = only;
    let full_boot = mode == RunMode::Run && options.only.is_none() && !exclude.contains("logd");
    if private_logd.is_some() && (android_logd || !full_boot) {
        usage();
    }
    options.exclude = exclude;
    options.linux_run = linux_run;
    if gpu.is_some() && gpu_daemon.is_some() {
        usage();
    }
    options.gpu_daemon = gpu_daemon;
    options.gpu = gpu;
    options.vulkan = vulkan;
    options.display = display;
    options.trace = trace;
    if !binder_capture.is_empty() && binder_trace.is_none() {
        usage();
    }
    options.binder_trace = binder_trace;
    options.binder_capture = binder_capture;
    options.package_constructor_capture = package_constructor_capture;
    options.binder_shadow = match (binder_shadow, binder_shadow_log) {
        (None, None) => None,
        (Some(names), Some(log)) => Some((names, log)),
        _ => usage(),
    };
    options.timeout = timeout;
    options.userdata = userdata;
    options.ce_keychain = ce_keychain;
    options.merge_androidboot(androidboot);
    let mut boot = match Boot::prepare(options) {
        Ok(boot) => boot,
        // Nothing has started: a stop then is a clean one.
        Err(error) if error == boot::STOPPED_PREPARING => {
            eprintln!("guest-init: {error}");
            std::process::exit(0);
        }
        Err(error) => {
            eprintln!("guest-init: {error}");
            std::process::exit(1);
        }
    };
    if full_boot
        && !android_logd
        && private_logd.is_none()
        && boot.property("ro.vendor.aim.logd").as_deref() == Some("native")
    {
        private_logd = image_logd;
    }
    if let Some(program) = private_logd {
        if let Err(error) = boot.start_private_logd(&program) {
            boot.executor.fatal = Some(format!("private logd: {error}"));
        }
    }
    let report = boot.run().clone();
    // A process generation can retain kernel mappings after its Rust owners
    // have shut down. Its parent detaches after exit; on reboot, the next
    // exec generation normally detaches the exact stale attachment first.
    if let Err(error) = boot.handoff_data_detach() {
        eprintln!("guest-init: DATA detach handoff: {error}");
        std::process::exit(1);
    }
    if !quiet {
        for diagnostic in &report.diagnostics {
            println!("diag: {diagnostic}");
        }
        for command in &report.commands {
            let executed = &command.executed;
            let result = match &executed.result {
                Ok(()) => String::new(),
                Err(error) => format!("  ERROR: {error}"),
            };
            println!(
                "{:8.3} [{}] {}:{} {}{}",
                command.at.as_secs_f64(),
                executed.action,
                executed.file,
                executed.line,
                executed.command,
                result
            );
            for effect in &command.effects {
                println!("    {:<8} {}", effect.kind(), effect.text());
                if let aim_guest_init::fsops::Effect::Launch { pid, .. } = effect
                    && let Some((_, description)) = report.launches.iter().find(|(p, _)| p == pid)
                {
                    for line in description.lines() {
                        println!("      {line}");
                    }
                }
            }
        }
        for simulated in &report.simulated {
            println!("simulated: {simulated}");
        }
        for line in &report.log {
            println!("log: {line}");
        }
        for (at, what) in &report.timeline {
            println!("timeline: {:8.3} {what}", at.as_secs_f64());
        }
        println!("no-op reasons:");
        for (reason, count) in report.noop_reasons() {
            println!("  {count:>4}  {reason}");
        }
    }
    println!("triggers: {}", report.triggers.join(" "));
    println!("{}", report.summary());
    if let Some(fatal) = report.fatal.as_deref() {
        eprintln!("guest-init: native boot fatal: {fatal}");
        std::process::exit(1);
    }
    // A reboot into recovery (init's `reboot_into_recovery`, such as the
    // data wipe it asks for when /data cannot be encrypted) has no recovery
    // to go to: the boot ends with what recovery was asked to do.
    if let Some(command) = report
        .shutdown
        .as_deref()
        .filter(|command| command.starts_with("reboot,recovery"))
    {
        eprintln!("guest-init: reboot into recovery requested, and there is none: {command}");
        std::process::exit(1);
    }
    // A reboot restarts the device: the kernel's reboot(2) is this
    // process's to carry out, so the boot runs again from the start, with
    // the same behavior arguments and pid (which names the boot's binder, so its
    // keeper and shells find the new boot as they found the old).
    if mode == RunMode::Run
        && report
            .shutdown
            .as_deref()
            .is_some_and(|command| command.starts_with("reboot"))
    {
        eprintln!(
            "guest-init: native reboot requested: {}",
            report.shutdown.as_deref().unwrap()
        );
        let _ = std::io::stdout().flush();
        let args = reboot_arguments(std::env::args_os().skip(1), &capture_arguments);
        let error = std::env::current_exe()
            .map(|exe| Command::new(exe).args(args).exec())
            .unwrap_or_else(|error| error);
        eprintln!("guest-init: reboot: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }
    #[test]
    fn automatic_reboot_consumes_only_parser_recorded_capture_pairs() {
        let original = args(&[
            "--image",
            "derived image",
            "--package-constructor-capture",
            "first capture",
            "--display",
            "--package-constructor-capture",
            "--androidboot",
            "literal='$(shell)' \"words\" --package-constructor-capture",
            "--package-constructor-capture",
            "last capture",
            "--data",
            "data path",
            "--runtime",
            "runtime dir",
            "--run",
            "--binder-trace",
            "trace file",
            "--quiet",
        ]);
        let expected = args(&[
            "--image",
            "derived image",
            "--display",
            "--package-constructor-capture",
            "--androidboot",
            "literal='$(shell)' \"words\" --package-constructor-capture",
            "--data",
            "data path",
            "--runtime",
            "runtime dir",
            "--run",
            "--binder-trace",
            "trace file",
            "--quiet",
        ]);
        assert_eq!(reboot_arguments(original, &[2, 8]), expected);
    }
    #[test]
    fn behavior_args_and_raw_values_are_unchanged_without_capture_positions() {
        use std::os::unix::ffi::OsStringExt;
        let mut original = args(&[
            "--future-option",
            "--package-constructor-capture",
            "--userdata",
            "template path",
            "--linux-run",
            "loader path",
            "--gpu",
            "gpu path",
            "--vulkan",
            "vulkan path",
            "--binder-shadow",
            "package,permission",
            "--binder-shadow-log",
            "shadow file",
            "--timeout",
            "120",
            "--only",
            "zygote,vold",
            "--exclude",
            "audio",
            "--trace",
            "--run",
        ]);
        original.extend([
            OsString::from("--opaque-path"),
            OsString::from_vec(vec![b'd', 0xff]),
        ]);
        assert_eq!(reboot_arguments(original.clone(), &[]), original);
    }
}
