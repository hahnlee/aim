//! The command line.

use aim_host_display::{DEFAULT_HEADLESS_REFRESH_RATE, parse_headless_refresh_rate};
use std::path::PathBuf;

pub const USAGE: &str = "usage: aimctl [--data DIR] COMMAND

  start                 start the guest in the background (one per data directory)
  run                   the same in the foreground, until it stops or is stopped
  stop                  stop the guest
  status                boot state, uptime, CPU, memory and data image usage
  shell [COMMAND...]    a shell in the running guest, or COMMAND run by one
  apps                  the launcher apps
  install APK...        install an app, with its splits (the APKs are copied,
                        never changed)
  uninstall PACKAGE     uninstall an app
  open PACKAGE          open an app (in its own window in window mode)
  logs [--follow] [LOGCAT OPTION...]
                        the guest's log

  --data DIR            the data directory (default: ~/Library/Application Support/aim/data)
  --windows             one window per app (start/run)
  --headless            virtual display without windows (start/run)
  --video-stream        expose this display as a local H.264 stream (start/run)
  --refresh-rate HZ     headless refresh rate, 1 to 1000 Hz (default: 60)
  --image DIR           image root for start/run
  --host-runtime DIR    host programs for start/run
  --userdata DIR        data templates for start/run
  --binder-trace FILE    native Binder diagnostic trace for start/run
  --android-logd         use Android logd instead of the image default
  --private-logd         force native logging on a full guest
  --adb-port PORT        named TCP adb port for start/run (nonzero u16)
  --locale TAG           the guest's language, such as en-US, instead of the
                        Mac's (start/run)";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayOptions {
    pub mode: DisplayMode,
    pub video_stream: bool,
}

impl DisplayOptions {
    pub fn run_args(self) -> Vec<String> {
        let mut args = self.mode.run_args();
        if self.video_stream {
            args.push("--video-stream".into());
        }
        args
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DisplayMode {
    #[default]
    Device,
    Windows,
    Headless(u16),
}

impl DisplayMode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Windows => "windows",
            Self::Headless(_) => "headless",
        }
    }

    /// The display selection that background start passes to its resident run.
    pub fn run_args(self) -> Vec<String> {
        match self {
            Self::Device => vec![],
            Self::Windows => vec!["--windows".into()],
            Self::Headless(hz) => {
                vec!["--headless".into(), "--refresh-rate".into(), hz.to_string()]
            }
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Help,
    Start(DisplayOptions),
    Run(DisplayOptions),
    Stop,
    Status,
    Shell(Vec<String>),
    Apps,
    Install(Vec<PathBuf>),
    Uninstall(String),
    Open(String),
    Logs { follow: bool, args: Vec<String> },
}

#[derive(Debug, PartialEq)]
pub struct Args {
    pub data: Option<PathBuf>,
    pub inputs: crate::inputs::Selection,
    pub command: Command,
}

fn usage_error(what: String) -> String {
    format!("{what}\n{USAGE}")
}

/// Parses aimctl's arguments (without the program name). `--data` may
/// come before or after the command's name; a shell's command and the
/// options forwarded to logcat are taken verbatim.
pub fn parse(argv: &[String]) -> Result<Args, String> {
    let mut data = None;
    let mut inputs = crate::inputs::Selection::default();
    let mut it = argv.iter();
    let value = |it: &mut std::slice::Iter<String>, option: &str| {
        it.next()
            .map(PathBuf::from)
            .ok_or_else(|| usage_error(format!("{option} needs a value")))
    };
    let name = loop {
        match it.next().map(String::as_str) {
            None => return Err(USAGE.into()),
            Some("--data") => data = Some(value(&mut it, "--data")?),
            Some("--image") => inputs.image = Some(value(&mut it, "--image")?),
            Some("--host-runtime") => inputs.host_runtime = Some(value(&mut it, "--host-runtime")?),
            Some("--userdata") => inputs.userdata = Some(value(&mut it, "--userdata")?),
            Some("--adb-port") => {
                if inputs.adb_port.is_some() {
                    return Err(usage_error("duplicate --adb-port".into()));
                }
                inputs.adb_port = Some(crate::inputs::parse_adb_port(
                    it.next()
                        .ok_or_else(|| usage_error("--adb-port needs a value".into()))?,
                )?);
            }
            Some("--binder-trace") => {
                if inputs.binder_trace.is_some() {
                    return Err(usage_error("duplicate --binder-trace".into()));
                }
                inputs.binder_trace = Some(value(&mut it, "--binder-trace")?);
            }
            Some("-h" | "--help" | "help") => {
                return Ok(Args {
                    data,
                    inputs,
                    command: Command::Help,
                });
            }
            Some(s) if s.starts_with('-') => {
                return Err(usage_error(format!("unknown option {s}")));
            }
            Some(s) => break s,
        }
    };
    let (mut windows, mut follow, mut verbatim) = (false, false, false);
    let mut headless = false;
    let mut video_stream = false;
    let mut refresh_rate = None;
    let mut rest: Vec<String> = Vec::new();
    while let Some(a) = it.next() {
        if verbatim || (name == "shell" && !rest.is_empty()) {
            rest.push(a.clone());
            continue;
        }
        match a.as_str() {
            "--" => verbatim = true,
            "--data" => data = Some(value(&mut it, "--data")?),
            "--private-logd" | "--android-logd" if matches!(name, "start" | "run") => {
                if inputs.private_logd.replace(a == "--private-logd").is_some() {
                    return Err(usage_error("choose one log daemon".into()));
                }
            }
            "--image" if matches!(name, "start" | "run") => {
                inputs.image = Some(value(&mut it, "--image")?)
            }
            "--host-runtime" if matches!(name, "start" | "run") => {
                inputs.host_runtime = Some(value(&mut it, "--host-runtime")?)
            }
            "--userdata" if matches!(name, "start" | "run") => {
                inputs.userdata = Some(value(&mut it, "--userdata")?)
            }
            "--adb-port" if matches!(name, "start" | "run") => {
                if inputs.adb_port.is_some() {
                    return Err(usage_error("duplicate --adb-port".into()));
                }
                inputs.adb_port = Some(crate::inputs::parse_adb_port(
                    it.next()
                        .ok_or_else(|| usage_error("--adb-port needs a value".into()))?,
                )?);
            }
            "--binder-trace" if matches!(name, "start" | "run") => {
                if inputs.binder_trace.is_some() {
                    return Err(usage_error("duplicate --binder-trace".into()));
                }
                inputs.binder_trace = Some(value(&mut it, "--binder-trace")?);
            }
            "--locale" if matches!(name, "start" | "run") => {
                let tag = it
                    .next()
                    .ok_or_else(|| usage_error("--locale needs a value".into()))?;
                if !tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    return Err(usage_error(format!("--locale {tag}: not a language tag")));
                }
                inputs.locale = Some(tag.clone());
            }
            "--video-stream" if matches!(name, "start" | "run") => video_stream = true,
            "--windows" if matches!(name, "start" | "run") => windows = true,
            "--headless" if matches!(name, "start" | "run") => headless = true,
            "--refresh-rate" if matches!(name, "start" | "run") => {
                if refresh_rate.is_some() {
                    return Err(usage_error("duplicate --refresh-rate".into()));
                }
                let hz = it
                    .next()
                    .ok_or_else(|| usage_error("--refresh-rate needs a value".into()))?;
                refresh_rate = Some(parse_headless_refresh_rate(hz)?);
            }
            "--follow" if name == "logs" => follow = true,
            s if s.starts_with('-') && name != "logs" => {
                return Err(usage_error(format!("{name}: unknown option {s}")));
            }
            _ => rest.push(a.clone()),
        }
    }
    let one = |rest: Vec<String>| match <[String; 1]>::try_from(rest) {
        Ok([v]) => Ok(v),
        Err(_) => Err(usage_error(format!("{name} takes one argument"))),
    };
    let none = |rest: &[String]| match rest {
        [] => Ok(()),
        _ => Err(usage_error(format!("{name} takes no arguments"))),
    };
    let mode = match (windows, headless, refresh_rate) {
        (true, true, _) => {
            return Err(usage_error(
                "--windows and --headless are mutually exclusive".into(),
            ));
        }
        (_, false, Some(_)) => {
            return Err(usage_error("--refresh-rate requires --headless".into()));
        }
        (_, true, hz) => DisplayMode::Headless(hz.unwrap_or(DEFAULT_HEADLESS_REFRESH_RATE)),
        (true, false, None) => DisplayMode::Windows,
        (false, false, None) => DisplayMode::Device,
    };
    let display = DisplayOptions { mode, video_stream };
    let command = match name {
        "start" => none(&rest).map(|_| Command::Start(display))?,
        "run" => none(&rest).map(|_| Command::Run(display))?,
        "stop" => none(&rest).map(|_| Command::Stop)?,
        "status" => none(&rest).map(|_| Command::Status)?,
        "apps" => none(&rest).map(|_| Command::Apps)?,
        "shell" => Command::Shell(rest),
        "install" if rest.is_empty() => return Err(usage_error("install needs an APK".into())),
        "install" => Command::Install(rest.into_iter().map(PathBuf::from).collect()),
        "uninstall" => Command::Uninstall(one(rest)?),
        "open" => Command::Open(one(rest)?),
        "logs" => Command::Logs { follow, args: rest },
        _ => return Err(usage_error(format!("unknown command {name}"))),
    };
    if !matches!(command, Command::Start(_) | Command::Run(_))
        && inputs != crate::inputs::Selection::default()
    {
        return Err(usage_error(
            "image, runtime, userdata and diagnostics can only be selected for start/run".into(),
        ));
    }
    Ok(Args {
        data,
        inputs,
        command,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &str) -> Result<Args, String> {
        let argv: Vec<String> = args.split_whitespace().map(String::from).collect();
        parse(&argv)
    }

    fn command(args: &str) -> Command {
        p(args).unwrap().command
    }

    #[test]
    fn video_stream_is_explicit_and_forwarded_for_all_display_modes() {
        for (flags, mode) in [
            ("", DisplayMode::Device),
            ("--windows", DisplayMode::Windows),
            ("--headless --refresh-rate 120", DisplayMode::Headless(120)),
        ] {
            let options = DisplayOptions {
                mode,
                video_stream: true,
            };
            assert_eq!(
                command(&format!("start {flags} --video-stream")),
                Command::Start(options)
            );
            assert_eq!(
                command(&format!("run {}", options.run_args().join(" "))),
                Command::Run(options)
            );
        }
        assert!(p("status --video-stream").is_err());
    }

    #[test]
    fn logging_defaults_to_the_image_in_all_display_modes() {
        for args in ["start", "run --windows", "start --headless"] {
            assert_eq!(p(args).unwrap().inputs.private_logd, None);
        }
        assert_eq!(
            p("run --android-logd").unwrap().inputs.private_logd,
            Some(false)
        );
        assert!(p("start --private-logd --android-logd").is_err());
        let a = p("start --headless --data /d --private-logd").unwrap();
        assert_eq!(a.inputs.private_logd, Some(true));
        assert_eq!(
            command("shell echo --private-logd"),
            Command::Shell(vec!["echo".into(), "--private-logd".into()])
        );
    }

    #[test]
    fn data_before_or_after_the_command() {
        for args in ["--data /d start --windows", "start --windows --data /d"] {
            assert_eq!(
                p(args).unwrap(),
                Args {
                    data: Some("/d".into()),
                    inputs: crate::inputs::Selection::default(),
                    command: Command::Start(DisplayOptions {
                        mode: DisplayMode::Windows,
                        ..Default::default()
                    })
                }
            );
        }
        assert_eq!(p("status").unwrap().data, None);
        assert!(p("--data").is_err());
        assert!(p("status --data").is_err());
    }

    #[test]
    fn headless_rate_survives_start_to_run() {
        for (options, hz) in [
            ("--headless", 60),
            ("--headless --refresh-rate 1", 1),
            ("--headless --refresh-rate 60", 60),
            ("--refresh-rate 90 --headless", 90),
            ("--headless --refresh-rate 120", 120),
            ("--headless --refresh-rate 1000", 1000),
        ] {
            let Command::Start(display) = command(&format!("start {options}")) else {
                panic!()
            };
            assert_eq!(display.mode, DisplayMode::Headless(hz));
            assert!(!display.video_stream);
            assert_eq!(
                command(&format!("run {}", display.run_args().join(" "))),
                Command::Run(display)
            );
        }
        for options in [
            "--headless --refresh-rate",
            "--headless --refresh-rate 0",
            "--headless --refresh-rate 1001",
            "--headless --refresh-rate 59.94",
            "--headless --refresh-rate -1",
            "--headless --refresh-rate +1",
            "--headless --refresh-rate 60 --refresh-rate 90",
            "--refresh-rate 90",
            "--windows --headless",
        ] {
            for cmd in ["start", "run"] {
                assert!(p(&format!("{cmd} {options}")).is_err(), "{cmd} {options}");
            }
        }
        assert!(p("status --headless").is_err());
    }

    #[test]
    fn commands() {
        assert_eq!(command("start"), Command::Start(DisplayOptions::default()));
        assert_eq!(
            command("run --windows"),
            Command::Run(DisplayOptions {
                mode: DisplayMode::Windows,
                ..Default::default()
            })
        );
        assert_eq!(command("stop"), Command::Stop);
        assert_eq!(command("apps"), Command::Apps);
        assert_eq!(
            command("install a.apk b.apk"),
            Command::Install(vec!["a.apk".into(), "b.apk".into()])
        );
        assert_eq!(
            command("uninstall com.x"),
            Command::Uninstall("com.x".into())
        );
        assert_eq!(command("open com.x"), Command::Open("com.x".into()));
        assert_eq!(command("--help"), Command::Help);
    }

    #[test]
    fn selected_inputs_are_start_options_and_shell_arguments_stay_verbatim() {
        for command in [
            "--image /i --host-runtime /r --userdata /u start",
            "run --image /i --host-runtime /r --userdata /u",
        ] {
            let selected = p(command).unwrap().inputs;
            assert_eq!(selected.image, Some("/i".into()));
            assert_eq!(selected.host_runtime, Some("/r".into()));
            assert_eq!(selected.userdata, Some("/u".into()));
        }
        assert!(p("--image /i status").is_err());
        assert!(p("start --host-runtime").is_err());
        assert_eq!(
            command("shell echo --image /i"),
            Command::Shell(vec!["echo".into(), "--image".into(), "/i".into()])
        );
    }

    #[test]
    fn adb_port_is_nonzero_start_run_configuration_not_a_shell_option() {
        for command in ["--adb-port 5637 start", "run --adb-port 65535"] {
            assert!(p(command).unwrap().inputs.adb_port.is_some());
        }
        for command in [
            "start --adb-port",
            "start --adb-port 0",
            "run --adb-port 65536",
            "start --adb-port -1",
            "start --adb-port +1",
            "--adb-port 1 start --adb-port 2",
            "--adb-port 5637 status",
        ] {
            assert!(p(command).is_err(), "{command}");
        }
        assert_eq!(
            command("shell echo --adb-port 5637"),
            Command::Shell(vec!["echo".into(), "--adb-port".into(), "5637".into()])
        );
    }

    #[test]
    fn binder_trace_is_explicit_start_run_only_and_shell_arguments_stay_verbatim() {
        for command in ["--binder-trace /trace start", "run --binder-trace /trace"] {
            assert_eq!(
                p(command).unwrap().inputs.binder_trace,
                Some("/trace".into())
            );
        }
        assert!(p("start --binder-trace").is_err());
        assert!(p("start --binder-trace /a --binder-trace /b").is_err());
        assert!(p("--binder-trace /a status").is_err());
        assert_eq!(
            command("shell echo --binder-trace /trace"),
            Command::Shell(vec![
                "echo".into(),
                "--binder-trace".into(),
                "/trace".into()
            ])
        );
    }

    #[test]
    fn a_shells_command_is_verbatim() {
        assert_eq!(command("shell"), Command::Shell(vec![]));
        assert_eq!(
            command("shell --data /d ls -l --data"),
            Command::Shell(vec!["ls".into(), "-l".into(), "--data".into()])
        );
        assert_eq!(p("shell --data /d ls").unwrap().data, Some("/d".into()));
        assert_eq!(command("shell -- -x"), Command::Shell(vec!["-x".into()]));
        assert!(p("shell -x").is_err());
    }

    #[test]
    fn logcat_options_are_forwarded() {
        assert_eq!(
            command("logs --follow -s ActivityManager"),
            Command::Logs {
                follow: true,
                args: vec!["-s".into(), "ActivityManager".into()]
            }
        );
        assert_eq!(
            command("logs"),
            Command::Logs {
                follow: false,
                args: vec![]
            }
        );
    }

    #[test]
    fn mistakes() {
        for args in [
            "",
            "frobnicate",
            "--verbose status",
            "stop --windows",
            "status now",
            "install",
            "uninstall",
            "open a b",
            "start -w",
        ] {
            assert!(p(args).is_err(), "{args:?}");
        }
    }
}
