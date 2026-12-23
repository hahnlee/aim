//! Native controller of guest process admission (#1189).
//! Only native process admission registers owners; Mach request payloads cannot.
use crate::{
    posix_control::{Endpoint, Frame, Operation, Owner, Request},
    process_namespace::ProcessIdentity,
};
use std::{
    collections::BTreeMap,
    io,
    os::fd::{AsRawFd, FromRawFd},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

mod controller;
mod state;

pub use controller::Controller;
use state::State;

fn error(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}
type Key = (i32, u64, u64);
#[derive(Clone, Copy, Debug)]
pub struct Credentials {
    pub uid: u32,
    pub effective_uid: u32,
    pub effective_capabilities: u64,
}
/// Read the kernel-published identity for this exact registered incarnation.
pub fn read_credentials(
    table: &std::path::Path,
    actor: ProcessIdentity,
) -> io::Result<Credentials> {
    let namespace = crate::process_namespace::mount_namespace_of(table, actor)?;
    let text = match crate::process_identity::lookup(table, actor.host_pid)? {
        Some(text) => text,
        None => read_regular(table, actor)?,
    };
    if text.len() > 65536 {
        return Err(error(libc::EPROTO));
    }
    let (mut uid, mut euid, mut capabilities) = (None, None, None);
    for line in text.lines() {
        let Some((name, value)) = line.split_once('\t') else {
            continue;
        };
        match name {
            "uid" => {
                if uid.is_some() {
                    return Err(error(libc::EPROTO));
                }
                uid = Some(value.parse::<u32>().map_err(|_| error(libc::EPROTO))?);
            }
            "euid" => {
                if euid.is_some() {
                    return Err(error(libc::EPROTO));
                }
                euid = Some(value.parse::<u32>().map_err(|_| error(libc::EPROTO))?);
            }
            "cap_effective" => {
                if capabilities.is_some() {
                    return Err(error(libc::EPROTO));
                }
                capabilities = Some(
                    match value.strip_prefix("0x") {
                        Some(value) => u64::from_str_radix(value, 16),
                        None => value.parse(),
                    }
                    .map_err(|_| error(libc::EPROTO))?,
                );
            }
            _ => {}
        }
    }
    let uid = uid.ok_or_else(|| error(libc::EPROTO))?;
    let effective_capabilities = capabilities.ok_or_else(|| error(libc::EPROTO))?;
    if !actor.is_live() || crate::process_namespace::mount_namespace_of(table, actor)? != namespace
    {
        return Err(error(libc::ESRCH));
    }
    // The v1 identity writer omits euid exactly when it equals uid.
    Ok(Credentials {
        uid,
        effective_uid: euid.unwrap_or(uid),
        effective_capabilities,
    })
}
fn read_regular(table: &std::path::Path, actor: ProcessIdentity) -> io::Result<String> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let mut record = crate::private_fd::PrivateFile::allocate(|| {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(table.join(actor.host_pid.to_string()))
    })?;
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(record.as_raw_fd(), &mut stat) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(error(libc::EPROTO));
    }
    loop {
        if unsafe { libc::flock(record.as_raw_fd(), libc::LOCK_SH) } == 0 {
            break;
        }
        let failure = io::Error::last_os_error();
        if failure.kind() != io::ErrorKind::Interrupted {
            return Err(failure);
        }
    }
    let mut text = String::new();
    record.by_ref().take(65537).read_to_string(&mut text)?;
    Ok(text)
}
fn key(p: ProcessIdentity) -> Key {
    (p.host_pid, p.start_seconds, p.start_microseconds)
}
fn admission_diagnostic(arguments: std::fmt::Arguments<'_>) {
    use std::io::Write;
    // Diagnostics must not replace the original owner error if stderr is closed.
    let _ = writeln!(io::stderr().lock(), "{arguments}");
}
fn admission_failure(stage: &str, actor: ProcessIdentity, failure: io::Error) -> io::Error {
    admission_diagnostic(format_args!(
        "[posix-owner] stage={stage} controller_pid={} actor={actor:?} host_errno={:?} error={failure}",
        std::process::id(),
        failure.raw_os_error()
    ));
    failure
}
#[derive(Clone, Debug)]
pub struct OwnerConfig {
    pub endpoint: String,
    pub process: ProcessIdentity,
}
impl OwnerConfig {
    /// Native init publishes this locator. Its authority is the separately
    /// retained init identity and audited Mach peer, not filesystem ownership.
    pub fn write(&self, path: &std::path::Path) -> io::Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        if !self.process.is_live()
            || self.endpoint.is_empty()
            || self.endpoint.contains(['\t', '\n', '\0'])
        {
            return Err(error(libc::EINVAL));
        }
        let text = format!(
            "AIMPOSIX1\t{}\t{}\t{}\t{}\n",
            self.process.host_pid,
            self.process.start_seconds,
            self.process.start_microseconds,
            self.endpoint
        );
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        // This locator is valid only while the owning process is live.
        file.write_all(text.as_bytes())
    }
    pub fn read(path: &std::path::Path, init: ProcessIdentity) -> io::Result<Self> {
        let config = Self::read_standalone(path)?;
        if config.process != init {
            return Err(error(libc::EPERM));
        }
        Ok(config)
    }
    /// A standalone launch retains its native watcher's private locator.
    /// Every reply must still authenticate that exact controller incarnation.
    pub fn read_standalone(path: &std::path::Path) -> io::Result<Self> {
        use std::{
            io::Read,
            os::unix::fs::{MetadataExt, OpenOptionsExt},
        };
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(error(libc::EPERM));
        }
        let mut text = String::new();
        file.by_ref().take(1025).read_to_string(&mut text)?;
        if text.len() > 1024 || !text.ends_with('\n') {
            return Err(error(libc::EPROTO));
        }
        let fields = text.trim_end_matches('\n').split('\t').collect::<Vec<_>>();
        if fields.len() != 5 || fields[0] != "AIMPOSIX1" || fields[4].is_empty() {
            return Err(error(libc::EPROTO));
        }
        let process = ProcessIdentity {
            host_pid: fields[1].parse().map_err(|_| error(libc::EPROTO))?,
            start_seconds: fields[2].parse().map_err(|_| error(libc::EPROTO))?,
            start_microseconds: fields[3].parse().map_err(|_| error(libc::EPROTO))?,
        };
        if !process.is_live() {
            return Err(error(libc::EPERM));
        }
        Ok(Self {
            endpoint: fields[4].into(),
            process,
        })
    }
}
#[derive(Clone)]
struct Namespace {
    table: PathBuf,
    init: crate::process_namespace::InitRegistration,
    standalone: bool,
}
/// Owner exits, as the kernel reports them, so a request retires the dead
/// without probing every live owner.
struct Exits {
    queue: crate::private_fd::PrivateFd,
    unwatched: AtomicBool,
}
impl Exits {
    fn new() -> io::Result<Self> {
        let queue = crate::private_fd::PrivateFd::allocate(|| {
            let fd = unsafe { libc::kqueue() };
            if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
            }
        })?;
        Ok(Self {
            queue,
            unwatched: AtomicBool::new(false),
        })
    }
    /// An owner that exited, or was replaced, before its watch began is left to
    /// the next scan.
    fn watch(&self, process: ProcessIdentity) {
        let event = libc::kevent {
            ident: process.host_pid as usize,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        if unsafe {
            libc::kevent(
                self.queue.as_raw_fd(),
                &event,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        } < 0
            || !process.is_live()
        {
            self.unwatched.store(true, Ordering::Release);
        }
    }
    /// Whether an owner may have exited since the last call.
    fn any(&self) -> bool {
        let mut exited = self.unwatched.swap(false, Ordering::AcqRel);
        let mut events: [libc::kevent; 64] = unsafe { std::mem::zeroed() };
        let zero = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        loop {
            let count = unsafe {
                libc::kevent(
                    self.queue.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as i32,
                    &zero,
                )
            };
            if count != 0 {
                exited = true;
            }
            if count < events.len() as i32 {
                break exited;
            }
        }
    }
}

#[cfg(test)]
mod standalone_tests;

#[cfg(test)]
mod mount_fixture {
    use crate as aim_storage;
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../aim-storage/tests/support/mount_fixture.rs"
    ));
}
