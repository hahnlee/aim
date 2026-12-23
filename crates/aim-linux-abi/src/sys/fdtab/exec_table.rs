//! The table handed across `execve`, and its start in a new process.

use super::export::install_pty_from;
use super::*;

pub(crate) fn regular_exec_text() -> Result<String, crate::errno::Errno> {
    let mut records = Vec::new();
    for (fd, kind) in TABLE.read().iter() {
        if !visible(*fd) {
            continue;
        }
        let flags = unsafe { libc::fcntl(*fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(crate::errno::last());
        }
        use std::os::fd::AsRawFd;
        match kind {
            Kind::Regular(description) => records.push(format!(
                "{}\t{}\t{}",
                fd,
                description.flags,
                description
                    .writer
                    .as_ref()
                    .map(|writer| writer.descriptor().as_raw_fd())
                    .unwrap_or(-1)
            )),
            Kind::Path(description) => {
                let mut bytes = description.flags.to_le_bytes().to_vec();
                let mount = description.mount.as_deref().unwrap_or_default();
                bytes.extend_from_slice(&(mount.len() as u32).to_le_bytes());
                bytes.extend_from_slice(mount.as_bytes());
                if let Some(reference) = &description.reference {
                    bytes.extend_from_slice(&reference.encode());
                }
                let hex = bytes
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                records.push(format!("path\t{fd}\t{hex}"));
            }
            Kind::Pty(description) => records.push(format!(
                "pty\t{}\t{}",
                fd,
                description.carrier()?.as_raw_fd()
            )),
            Kind::Signal(description) => records.push(format!(
                "signal\t{fd}\t{}",
                crate::sys::signalfd::shared(description).as_raw_fd()
            )),
            _ => {}
        }
    }
    Ok(records.join("\n"))
}

pub(crate) struct ExecWriterFlags(Vec<(Kind, i32, i32)>);

impl Drop for ExecWriterFlags {
    fn drop(&mut self) {
        for (_, fd, flags) in &self.0 {
            unsafe {
                libc::fcntl(*fd, libc::F_SETFD, *flags);
            }
        }
    }
}

pub(crate) fn prepare_regular_exec() -> Result<ExecWriterFlags, crate::errno::Errno> {
    use std::os::fd::AsRawFd;
    let mut changed = ExecWriterFlags(Vec::new());
    let mut writers = std::collections::HashSet::new();
    for (guest, kind) in
        fds_where(|kind| matches!(kind, Kind::Regular(_) | Kind::Pty(_) | Kind::Signal(_)))
    {
        if !visible(guest) {
            continue;
        }
        let guest_flags = unsafe { libc::fcntl(guest, libc::F_GETFD) };
        if guest_flags < 0 {
            return Err(crate::errno::last());
        }
        let descriptor = match &kind {
            Kind::Regular(description) => description
                .writer
                .as_ref()
                .map(|writer| writer.descriptor()),
            Kind::Pty(description) => Some(description.carrier()?),
            Kind::Signal(description) => Some(crate::sys::signalfd::shared(description)),
            _ => None,
        };
        if let Some(descriptor) = descriptor {
            let fd = descriptor.as_raw_fd();
            if !writers.insert(fd) {
                continue;
            }
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags < 0 {
                return Err(crate::errno::last());
            }
            if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
                return Err(crate::errno::last());
            }
            // Retain the original descriptor, not a dup: FD_CLOEXEC is local.
            changed.0.push((kind, fd, flags));
        }
    }
    Ok(changed)
}

pub(crate) fn restore_regular_exec(text: &str) -> Result<(), crate::errno::Errno> {
    let mut inherited = Vec::new();
    let mut signals = std::collections::HashMap::new();
    for line in text.lines() {
        let fields = line.split('\t').collect::<Vec<_>>();
        if fields.len() != 3 {
            return Err(crate::errno::EINVAL);
        }
        if fields[0] == "path" {
            let fd = fields[1].parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
            let hex = fields[2];
            if !hex.is_ascii() || hex.len() < 16 || hex.len() % 2 != 0 {
                return Err(crate::errno::EINVAL);
            }
            let bytes = (0..hex.len())
                .step_by(2)
                .map(|at| {
                    u8::from_str_radix(&hex[at..at + 2], 16).map_err(|_| crate::errno::EINVAL)
                })
                .collect::<Result<Vec<_>, _>>()?;
            let flags = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            if flags & crate::sys::fs::O_PATH == 0
                || flags & !(crate::sys::fs::O_PATH | 0o40000 | 0o100000) != 0
            {
                return Err(crate::errno::EINVAL);
            }
            let (mount, reference) = bytes[8..]
                .split_first_chunk()
                .and_then(|(len, rest)| rest.split_at_checked(u32::from_le_bytes(*len) as usize))
                .ok_or(crate::errno::EINVAL)?;
            let mount = (!mount.is_empty())
                .then(|| String::from_utf8(mount.to_vec()).map_err(|_| crate::errno::EINVAL))
                .transpose()?;
            let reference = (!reference.is_empty())
                .then(|| aim_binder_host::path_file::PathReference::decode(reference))
                .transpose()
                .map_err(|error| {
                    crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
                })?;
            require_guest_visible(fd)?;
            if let Some(reference) = &reference {
                reference.stat(fd).map_err(|error| {
                    crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
                })?;
            }
            insert(
                fd,
                Kind::Path(Arc::new(PathDescription {
                    flags,
                    mount,
                    reference,
                    proof: Mutex::new(None),
                })),
            );
            continue;
        }
        if fields[0] == "signal" {
            let fd = fields[1].parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
            let shared = fields[2].parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
            require_guest_visible(fd)?;
            let description = match signals.entry(shared) {
                std::collections::hash_map::Entry::Occupied(entry) => Arc::clone(entry.get()),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    Arc::clone(entry.insert(crate::sys::signalfd::load(shared)?))
                }
            };
            if !inherited.contains(&shared) {
                inherited.push(shared);
            }
            crate::sys::signalfd::install(fd, &description)?;
            insert(fd, Kind::Signal(description));
            publish_guest(fd)?;
            continue;
        }
        if fields[0] == "pty" {
            let fd = fields[1].parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
            let carrier = fields[2].parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
            require_guest_visible(fd)?;
            install_pty_from(fd, carrier)?;
            publish_guest(fd)?;
            if !inherited.contains(&carrier) {
                inherited.push(carrier);
            }
            continue;
        }
        let fd = fields[0].parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
        let flags = fields[1].parse::<u64>().map_err(|_| crate::errno::EINVAL)?;
        let writer = fields[2].parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
        require_guest_visible(fd)?;
        let description =
            crate::sys::regular_file::restore(fd, flags, (writer >= 0).then_some(writer))?;
        insert(fd, Kind::Regular(description));
        publish_guest(fd)?;
        if writer >= 0 && !inherited.contains(&writer) {
            inherited.push(writer);
        }
    }
    for fd in inherited {
        let _guard = lifecycle();
        unhide(fd);
        if unsafe { libc::close(fd) } < 0 {
            return Err(crate::errno::last());
        }
        crate::sys::fd_visibility::private_closed(fd);
    }
    Ok(())
}

pub fn parse_socket_receipts(
    text: &str,
) -> Result<Vec<(i32, aim_storage::socket_inode::Receipt)>, crate::errno::Errno> {
    let mut receipts = Vec::new();
    if text.is_empty() {
        return Ok(receipts);
    }
    for record in text.split(',') {
        let (fd, hex) = record.split_once(':').ok_or(crate::errno::EINVAL)?;
        let fds = parse_guest_fds(fd)?;
        if fds.len() != 1
            || receipts.iter().any(|(old, _)| *old == fds[0])
            || hex.len() != 80
            || !hex.is_ascii()
        {
            return Err(crate::errno::EINVAL);
        }
        let mut bytes = [0; 40];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
                .map_err(|_| crate::errno::EINVAL)?;
        }
        let receipt = aim_storage::socket_inode::Receipt::from_bytes(&bytes).map_err(|error| {
            crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EINVAL))
        })?;
        receipts.push((fds[0], receipt));
    }
    Ok(receipts)
}

pub(crate) fn socket_exec_text() -> String {
    fds_where(|kind| matches!(kind, Kind::Sock(_)))
        .into_iter()
        .filter_map(|(fd, kind)| {
            let Kind::Sock(socket) = kind else {
                return None;
            };
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if !visible(fd) || flags < 0 {
                return None;
            }
            let receipt = (*socket.inode_allocation.lock().unwrap())?;
            Some(format!(
                "{fd}:{}",
                receipt
                    .to_bytes()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            ))
        })
        .collect::<Vec<_>>()
        .join(",")
}

pub fn parse_guest_fds(text: &str) -> Result<Vec<i32>, crate::errno::Errno> {
    let mut fds = Vec::new();
    if text.is_empty() {
        return Ok(fds);
    }
    for part in text.split(',') {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(crate::errno::EBADF);
        }
        let fd = part.parse::<i32>().map_err(|_| crate::errno::EBADF)?;
        if fds.contains(&fd) {
            return Err(crate::errno::EBADF);
        }
        fds.push(fd);
    }
    Ok(fds)
}

/// Take the fds a process was exec'd with as the guest's, as linux-run does
/// at start.
pub fn inherit(fds: &[i32]) -> Result<(), crate::errno::Errno> {
    bootstrap(fds.to_vec(), &[]).map_err(|error| error.errno)
}

#[derive(Debug)]
pub(crate) struct InheritedFdError {
    pub(super) fd: i32,
    pub(super) stage: &'static str,
    pub(super) errno: crate::errno::Errno,
    pub(super) flags: i32,
    mode: libc::mode_t,
    pub(super) path: Option<std::path::PathBuf>,
}

impl std::fmt::Display for InheritedFdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "fd={} stage={} errno={} flags={} mode={:#o} path={:?}",
            self.fd, self.stage, self.errno, self.flags, self.mode, self.path
        )
    }
}

pub(crate) fn bootstrap(
    inherited: Vec<i32>,
    receipts: &[(i32, aim_storage::socket_inode::Receipt)],
) -> Result<(), InheritedFdError> {
    let context = |fd, stage, errno| {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        unsafe { libc::fstat(fd, &mut stat) };
        InheritedFdError {
            fd,
            stage,
            errno,
            flags,
            mode: stat.st_mode,
            path: crate::xrt::fd_path(fd),
        }
    };
    if let Some((fd, _)) = receipts.iter().find(|(fd, _)| !inherited.contains(fd)) {
        return Err(context(*fd, "receipt inventory", crate::errno::EINVAL));
    }
    for fd in inherited {
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            return Err(context(fd, "validate", crate::errno::last()));
        }
        adopt(fd);
        crate::sys::dir::adopt(fd).map_err(|error| context(fd, "directory adoption", error))?;
        if let Some((_, receipt)) = receipts.iter().find(|(target, _)| *target == fd) {
            crate::sys::net::install_socket_receipt(fd, *receipt)
                .map_err(|error| context(fd, "socket receipt", error))?;
        }
        let _guard = lifecycle();
        publish_existing(fd).map_err(|error| context(fd, "publish", error))?;
    }
    Ok(())
}

/// Set up the table for this process: recognize inherited fds.
pub fn init() {
    crate::sys::display::init();
    crate::sys::host_descriptors::init();
    sync_file::init();
    adopt_inherited();
    hold_table_top();
}

/// Keep a descriptor at the top of the hidden range for the process's
/// life. A descriptor that is the process's highest costs Darwin about
/// 5 µs to open and close again, against 0.25 µs below another one:
/// Darwin trims its descriptor table to the highest descriptor and grows
/// it back on the next. A pin (`pin_guest`) is such a descriptor in every
/// ioctl, fcntl and blocking read or write, and is the highest one unless
/// something is held above it.
fn hold_table_top() {
    // SAFETY: plain getdtablesize.
    let top = unsafe { libc::getdtablesize() }.min(OPEN_MAX) - 1;
    if top < hidden_base() {
        return;
    }
    // SAFETY: a new descriptor of our own, moved to the top.
    let held = unsafe {
        let fd = libc::kqueue();
        if fd < 0 {
            crate::diag!(
                "descriptor table top: kqueue errno {}",
                crate::errno::last()
            );
            return;
        }
        let held = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, top);
        libc::close(fd);
        held
    };
    // Taken already: the table stays at full size either way.
    if held >= 0 {
        keep_hidden(held);
    }
}
