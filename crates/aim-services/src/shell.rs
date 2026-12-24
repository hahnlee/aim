//! `cmd <service> ...`: `IBinder.SHELL_COMMAND_TRANSACTION`, read as
//! `Binder.onTransact` reads it and answered as `ShellCommand.exec`
//! answers it: text on the caller's output and error, then the result
//! through its `ResultReceiver`.

use std::io::Write;
use std::sync::Arc;

use aim_binder_host::local::{LocalProcess, Strong};
use aim_binder_host::parcel::{Binder, Exception, Parcel, Reader, Result};
use aim_service_aidl::{WriteParcelable, com_android_internal_os_iresultreceiver as receiver};

/// `IBinder.SHELL_COMMAND_TRANSACTION`.
pub const SHELL_COMMAND_TRANSACTION: u32 = u32::from_be_bytes(*b"_CMD");

/// `Process.SHELL_UID` and `ROOT_UID`.
pub const SHELL_UID: u32 = 2000;
pub const ROOT_UID: u32 = 0;

/// One shell command's arguments and streams.
pub struct ShellCommand {
    pub args: Vec<String>,
    /// The next argument `next_arg` returns.
    next: usize,
    /// The argument an option was written with (`-n5`).
    attached: Option<String>,
    out: Option<aim_binder_host::server::RetainedFd>,
    err: Option<aim_binder_host::server::RetainedFd>,
    result: Option<Strong>,
}

/// A result's data, which `ShellCommand` never sends.
enum NoBundle {}

impl WriteParcelable for NoBundle {
    fn write_to(&self, _: &mut Parcel) {
        match *self {}
    }
}

impl ShellCommand {
    /// A call's data (`IBinder::shellCommand`): the input, output and error
    /// descriptors, the arguments, the shell callback and the result
    /// receiver.
    pub fn read(process: &Arc<LocalProcess>, r: &mut Reader<'_>) -> Result<Self> {
        let file = |r: &mut Reader<'_>| -> Result<Option<aim_binder_host::server::RetainedFd>> {
            let fd = r.read_fd()?;
            Ok(process
                .file(fd)
                .and_then(|f| aim_binder_host::server::file_fd(&f)))
        };
        r.read_fd()?; // no command reads its input
        let out = file(r)?;
        let err = file(r)?;
        let n = r.read_i32()?;
        let args = (0..n.max(0))
            .map(|_| r.read_string16().map(Option::unwrap_or_default))
            .collect::<Result<Vec<_>>>()?;
        r.read_binder()?; // no command opens a file through the shell
        let result = match r.read_binder()? {
            Some(Binder::Handle(handle)) => Some(process.strong(handle)),
            _ => None,
        };
        // Without an output nothing runs, and no result is sent.
        let err = err.or_else(|| out.as_ref().and_then(|o| o.try_clone().ok()));
        Ok(Self {
            args,
            next: 1,
            attached: None,
            out,
            err,
            result,
        })
    }

    /// Whether the command runs: `Binder.onTransact` runs it only with an
    /// output.
    pub fn has_output(&self) -> bool {
        self.out.is_some()
    }

    /// The check of `Binder.onShellCommand`, for a service that leaves it to
    /// it: anyone but root and the shell gets a result and an exception.
    pub fn from_adb(self, uid: u32) -> std::result::Result<Self, Exception> {
        if [ROOT_UID, SHELL_UID].contains(&uid) {
            return Ok(self);
        }
        self.finish(-1);
        Err(Exception::security(
            "Shell commands are only callable by ADB",
        ))
    }

    /// The command, the first argument.
    pub fn command(&self) -> Option<&str> {
        self.args.first().map(String::as_str)
    }

    /// `getNextOption`: the next argument if it is an option, or the
    /// exception it throws.
    pub fn next_option(&mut self) -> std::result::Result<Option<String>, String> {
        if self.attached.is_some() {
            return Err(format!(
                "java.lang.IllegalArgumentException: No argument expected after \"{}\"",
                self.args[self.next - 1]
            ));
        }
        let Some(arg) = self.args.get(self.next).filter(|a| a.starts_with('-')) else {
            return Ok(None);
        };
        self.next += 1;
        if arg == "--" {
            return Ok(None);
        }
        // `-n5` is `-n 5`.
        match arg.char_indices().nth(2) {
            Some((at, _)) if !arg.starts_with("--") => {
                self.attached = Some(arg[at..].to_string());
                Ok(Some(arg[..at].to_string()))
            }
            _ => Ok(Some(arg.clone())),
        }
    }

    /// `getNextArg`.
    pub fn next_arg(&mut self) -> Option<String> {
        if let Some(arg) = self.attached.take() {
            return Some(arg);
        }
        let arg = self.args.get(self.next).cloned()?;
        self.next += 1;
        Some(arg)
    }

    /// `getNextArgRequired`: the argument, or the exception it throws as
    /// `toString` prints it.
    pub fn next_arg_required(&mut self) -> std::result::Result<String, String> {
        self.next_arg().ok_or_else(|| {
            let previous = &self.args[self.next - 1];
            format!("java.lang.IllegalArgumentException: Argument expected after \"{previous}\"")
        })
    }

    /// A line on the output (`getOutPrintWriter().println`).
    pub fn println(&mut self, line: &str) {
        if let Some(out) = &mut self.out {
            let _ = writeln!(out, "{line}");
        }
    }

    /// A line on the error output (`getErrPrintWriter().println`).
    pub fn eprintln(&mut self, line: &str) {
        if let Some(err) = &mut self.err {
            let _ = writeln!(err, "{line}");
        }
    }

    /// `handleDefaultCommands` of a command that is not the service's own:
    /// its help, or that there is no such command.
    pub fn default_command(&mut self, command: Option<&str>, help: &str) -> i32 {
        match command {
            None | Some("help" | "-h") => self.println(help.trim_end_matches('\n')),
            Some(other) => self.println(&format!("Unknown command: {other}")),
        }
        -1
    }

    /// What `exec` prints for an exception the command threw.
    pub fn exception(&mut self, exception: &str) {
        let command = self.command().unwrap_or_default().to_string();
        if let Some(err) = &mut self.err {
            let _ = write!(
                err,
                "\nException occurred while executing '{command}':\n{exception}\n"
            );
        }
    }

    /// Sends the command's result: `ResultReceiver.send(result, null)`,
    /// one-way.
    pub fn finish(self, result: i32) {
        let Some(to) = self.result else { return };
        let mut data = Parcel::new();
        receiver::Send::<NoBundle> {
            result_code: result,
            result_data: None,
        }
        .write(&mut data);
        let _ = to.transact(receiver::SEND, &data, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(args: &[&str]) -> ShellCommand {
        ShellCommand {
            args: args.iter().map(|a| a.to_string()).collect(),
            next: 1,
            attached: None,
            out: None,
            err: None,
            result: None,
        }
    }

    #[test]
    fn arguments_are_read_as_the_original_reads_them() {
        let mut c = command(&["run", "one"]);
        assert_eq!(c.command(), Some("run"));
        assert_eq!(c.next_arg_required(), Ok("one".into()));
        assert_eq!(c.next_arg(), None);
        assert_eq!(
            c.next_arg_required(),
            Err("java.lang.IllegalArgumentException: Argument expected after \"one\"".into())
        );
    }

    #[test]
    fn options_are_read_as_the_original_reads_them() {
        let mut c = command(&["run", "-w", "5", "--user", "0", "-n7", "x", "-v"]);
        assert_eq!(c.next_option(), Ok(Some("-w".into())));
        assert_eq!(c.next_option(), Ok(None));
        assert_eq!(c.next_arg(), Some("5".into()));
        assert_eq!(c.next_option(), Ok(Some("--user".into())));
        assert_eq!(c.next_arg(), Some("0".into()));
        assert_eq!(c.next_option(), Ok(Some("-n".into())));
        assert!(c.next_option().is_err());
        assert_eq!(c.next_arg(), Some("7".into()));
        assert_eq!(c.next_arg(), Some("x".into()));
        assert_eq!(c.next_option(), Ok(Some("-v".into())));
        assert_eq!(c.next_option(), Ok(None));
        assert!(c.next_arg_required().is_err());
    }
}
