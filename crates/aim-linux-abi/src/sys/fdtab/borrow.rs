//! Descriptors pinned for the time of a call.

use super::*;
use crate::sys::poll::{Pipe, PipeEnd};

/// A stable host open description and retained Linux owner, captured together
/// under lifecycle admission. Blocking I/O never holds the lifecycle lock.
pub struct Pinned {
    pub(super) source: i32,
    pub(super) descriptor: Option<aim_storage::private_fd::PrivateFd>,
    pub(super) kind: Option<Kind>,
    pub(super) socket_allowed: bool,
    pub(super) fuse: Option<Arc<crate::sys::fuse_client::Open>>,
    borrowed: Option<Borrow>,
    pub(super) plain: Option<Plain>,
}

/// What an fd without Linux state is on the host, as far as I/O on it asks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Plain {
    /// A regular file, with its access mode.
    Regular(i32),
    Pipe(Pipe),
}

impl Plain {
    const PIPE: u16 = 0x80;
    const NAMED: u16 = 0x40;

    /// Never 0.
    fn to_word(self) -> u16 {
        match self {
            Self::Regular(access) => access as u16 + 1,
            Self::Pipe(pipe) => {
                let named = if pipe.named { Self::NAMED } else { 0 };
                Self::PIPE | named | pipe.end as u16 | (pipe.lock as u16) << 8
            }
        }
    }

    fn from_word(word: u16) -> Option<Self> {
        match word {
            0 => None,
            _ if word & Self::PIPE == 0 => Some(Self::Regular(word as i32 - 1)),
            _ => Some(Self::Pipe(Pipe {
                named: word & Self::NAMED != 0,
                end: [PipeEnd::Read, PipeEnd::Write, PipeEnd::Both][(word & 3) as usize],
                lock: (word >> 8) as u8,
            })),
        }
    }

    /// What is known of `fd`; the caller has found no Linux state for it.
    pub(super) fn known(fd: i32) -> Option<Self> {
        Self::from_word(PLAIN.get(fd as usize)?.load(Ordering::Relaxed))
    }

    fn note(self, fd: i32) {
        if let Some(slot) = PLAIN.get(fd as usize) {
            slot.store(self.to_word(), Ordering::Relaxed);
        }
    }
}

impl Pinned {
    pub fn descriptor(&self) -> std::os::fd::BorrowedFd<'_> {
        use std::os::fd::AsFd;
        match &self.borrowed {
            Some(borrow) => unsafe { std::os::fd::BorrowedFd::borrow_raw(borrow.0) },
            None => self.descriptor.as_ref().unwrap().as_fd(),
        }
    }
    pub fn kind(&self) -> Option<&Kind> {
        self.kind.as_ref()
    }
    /// Transfer the private pin to a regular file mapping. The pager
    /// owns the description separately and needs only the hidden carrier.
    pub(in crate::sys) fn into_mapping_file(
        mut self,
    ) -> std::io::Result<aim_storage::private_fd::PrivateFd> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        debug_assert!(matches!(self.kind, Some(Kind::Regular(_))));
        if self.fuse.is_none()
            && let Some(data) = self.descriptor.take()
        {
            let previous = TABLE.write().remove(&data.as_raw_fd());
            retire(previous);
            return Ok(data);
        }
        // A borrowed guest slot cannot outlive the syscall.
        aim_storage::private_fd::PrivateFd::allocate(|| {
            let fd =
                unsafe { libc::fcntl(self.descriptor().as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        })
    }
    pub fn socket_allowed(&self) -> bool {
        self.socket_allowed
    }
    /// [`pin_guest_write`]'s borrow of an AF_UNIX datagram socket.
    pub(in crate::sys) fn borrows_socket(&self) -> bool {
        self.socket_allowed && self.borrowed.is_some()
    }
    pub fn regular_access(&self) -> Option<i32> {
        match self.plain {
            Some(Plain::Regular(access)) => Some(access),
            _ => None,
        }
    }
    /// The pipe or FIFO this is, if it is one.
    pub(in crate::sys) fn pipe(&self) -> Option<Pipe> {
        match self.plain {
            Some(Plain::Pipe(pipe)) => Some(pipe),
            _ => None,
        }
    }
}

impl Drop for Pinned {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        if self.descriptor.is_none() {
            return;
        }
        let fd = self.descriptor().as_raw_fd();
        if let Some(file) = &self.fuse {
            crate::sys::fuse_client::remove_private_alias(fd, file);
        }
        let (previous, last_socket) = {
            let mut table = TABLE.write();
            let previous = table.remove(&fd);
            let last = match &self.kind {
                Some(Kind::Sock(socket)) => {
                    let same = |kind: &Kind| matches!(kind, Kind::Sock(other) if Arc::ptr_eq(socket, other));
                    // The source normally survives the call. A concurrent close or
                    // replacement still requires checking every remaining alias.
                    !table.get(&self.source).is_some_and(same) && !table.values().any(same)
                }
                _ => false,
            };
            (previous, last)
        };
        retire(previous);
        drop(self.descriptor.take());
        // A pin can outlive the public alias and discard its actual receive queue.
        if last_socket {
            crate::sys::close_effects::note_socket_close();
        }
    }
}

/// Overlapping Binder calls may share the hidden socket. Only callers keep
/// it alive, so the last return still closes it before fork acknowledgement.
pub(in crate::sys) fn pin_binder_ioctl(fd: i32) -> Result<Arc<Pinned>, crate::errno::Errno> {
    use std::sync::Weak;
    static LAST: Mutex<Option<(u32, u32, Weak<Pinned>)>> = Mutex::new(None);
    let pid = std::process::id();
    if let Some(_borrow) = try_borrow(fd) {
        require_guest_visible(fd)?;
        if let Some(Kind::Binder(file)) = get(fd)
            && let Ok(last) = LAST.try_lock()
            && let Some((owner, port, weak)) = last.as_ref()
            && *owner == pid
            && *port == file.port
            && let Some(pin) = weak.upgrade()
        {
            return Ok(pin);
        }
    }
    let pin = Arc::new(pin_guest(fd)?);
    if let Some(Kind::Binder(file)) = pin.kind()
        && let Ok(mut last) = LAST.try_lock()
    {
        *last = Some((pid, file.port, Arc::downgrade(&pin)));
    }
    Ok(pin)
}

pub fn pin_guest(fd: i32) -> Result<Pinned, crate::errno::Errno> {
    use std::os::fd::FromRawFd;
    install_storage_registrar().map_err(|_| crate::errno::EIO)?;
    let mut kind = None;
    let mut inherited_file = false;
    let mut socket_allowed = false;
    let mut fuse = None;
    let mut plain = None;
    let descriptor = aim_storage::private_fd::PrivateFd::allocate(|| {
        require_guest_visible(fd).map_err(std::io::Error::from_raw_os_error)?;
        // Binder sockets and verified regular files have known types. Keep the duplicate
        // through blocking IPC, but skip host type discovery under lifecycle.
        kind = get(fd);
        if kind.is_none() {
            plain = Plain::known(fd).filter(|plain| matches!(plain, Plain::Pipe(_)));
        }
        if plain.is_none() && !matches!(kind, Some(Kind::Binder(_) | Kind::Regular(_))) {
            // Only a descriptor the table does not know needs its host type.
            let is_socket = if kind.is_none() {
                let mut stat: libc::stat = unsafe { std::mem::zeroed() };
                if unsafe { libc::fstat(fd, &mut stat) } < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let ty = stat.st_mode & libc::S_IFMT;
                let is_socket = ty == libc::S_IFSOCK;
                if is_socket {
                    crate::sys::net::adopt(fd);
                    kind = get(fd);
                } else if ty == libc::S_IFDIR {
                    crate::sys::dir::adopt_directory(fd)
                        .map_err(std::io::Error::from_raw_os_error)?;
                    kind = get(fd);
                } else if let Some(pipe) = crate::sys::poll::pipe_of(fd, &stat) {
                    let found = Plain::Pipe(pipe);
                    found.note(fd);
                    plain = Some(found);
                }
                is_socket
            } else {
                matches!(kind, Some(Kind::Sock(_)))
            };
            fuse = crate::sys::fuse_client::get(fd);
            // The private duplicate shares this socket's FUSE marker.
            let marker = if is_socket && fuse.is_none() {
                crate::sys::fuse::marker(fd)
            } else {
                None
            };
            inherited_file = marker == Some(crate::sys::fuse::FILE_MARKER);
            socket_allowed = is_socket
                && matches!(kind, None | Some(Kind::Sock(_)))
                && marker != Some(crate::sys::fuse::DEVICE_MARKER)
                && fuse.is_none();
        }
        // Straight into the hidden range, so that hiding moves nothing.
        // The highest base a table can have needs no table size; a smaller
        // table refuses it.
        let mut held = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, OPEN_MAX * 3 / 4) };
        if held < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
            held = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, hidden_base()) };
        }
        if held < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(held) })
    })
    .map_err(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
    {
        use std::os::fd::AsRawFd;
        if let Some(file) = &fuse {
            crate::sys::fuse_client::install_private_alias(descriptor.as_raw_fd(), file.clone())?;
        } else if inherited_file {
            if let Some(error) = crate::sys::fuse_client::inherited_error(descriptor.as_raw_fd()) {
                return Err(error);
            }
            fuse = crate::sys::fuse_client::get(descriptor.as_raw_fd());
            if fuse.is_some() {
                socket_allowed = false;
            }
        }
        if let Some(kind) = &kind {
            insert(descriptor.as_raw_fd(), kind.clone());
        }
    }
    Ok(Pinned {
        source: fd,
        descriptor: Some(descriptor),
        kind,
        socket_allowed,
        fuse,
        borrowed: None,
        plain,
    })
}

/// Per guest fd: the borrows in flight (low 16 bits) and the closers waiting
/// for them (high bits). As Linux's fdget keeps the file for one syscall, a
/// borrow keeps the fd number from being closed or replaced under it.
static BORROWS: LazyLock<Box<[std::sync::atomic::AtomicU32]>> = LazyLock::new(|| {
    (0..hidden_base())
        .map(|_| std::sync::atomic::AtomicU32::new(0))
        .collect()
});

// What plain host descriptions are ([`Plain::to_word`]; zero is unknown).
// Owners are checked on every pin, before this cache; installation and exec
// adoption also invalidate it. The borrow, or for a pipe the lifecycle lock,
// serializes descriptor replacement; type/access mode are immutable.
pub(super) static PLAIN: [AtomicU16; SLOW_FDS] = [const { AtomicU16::new(0) }; SLOW_FDS];

pub(super) fn clear_plain(fd: i32) {
    if let Some(slot) = PLAIN.get(fd as usize) {
        slot.store(0, Ordering::Relaxed);
    }
    crate::sys::private_offset::forget(fd);
}

const CLOSER: u32 = 1 << 16;

thread_local! {static OWN_BORROWS:std::cell::RefCell<Vec<i32>>=const{std::cell::RefCell::new(Vec::new())};}

struct Borrow(i32);

impl Drop for Borrow {
    fn drop(&mut self) {
        OWN_BORROWS.with(|own| {
            let mut own = own.borrow_mut();
            if let Some(at) = own.iter().rposition(|fd| *fd == self.0) {
                own.swap_remove(at);
            }
        });
        BORROWS[self.0 as usize].fetch_sub(1, std::sync::atomic::Ordering::Release);
    }
}

/// A private mapping can borrow an already classified read-only file
/// while this thread alone owns the fd table. Otherwise keep a duplicate:
/// a concurrent close must not wait on VM or pager work.
pub(in crate::sys) fn pin_private_mapping(fd: i32) -> Result<Pinned, crate::errno::Errno> {
    if Plain::known(fd) == Some(Plain::Regular(libc::O_RDONLY))
        && !crate::sys::shared_files::active()
        && crate::sys::thread::alone()
    {
        return pin_guest_io(fd);
    }
    pin_guest(fd)
}

#[inline(always)]
fn try_borrow(fd: i32) -> Option<Borrow> {
    use std::sync::atomic::Ordering;
    let slot = BORROWS.get(fd as usize)?;
    if slot.fetch_add(1, Ordering::Acquire) >= CLOSER {
        slot.fetch_sub(1, Ordering::Release);
        return None;
    }
    OWN_BORROWS.with(|own| own.borrow_mut().push(fd));
    Some(Borrow(fd))
}

/// Capture the open description under the slot borrow. The arena keeps
/// BPF objects alive even after a concurrent close or dup3.
pub(in crate::sys) fn bpf_description(
    fd: i32,
) -> Result<Arc<crate::sys::bpf::Description>, crate::errno::Errno> {
    use std::os::fd::AsRawFd;
    if let Some(_borrow) = try_borrow(fd) {
        require_guest_visible(fd)?;
        if let Some(Kind::Bpf(open)) = get(fd) {
            return Ok(open);
        }
    }
    let pin = pin_guest(fd)?;
    crate::sys::bpf::Description::from_fd(pin.descriptor().as_raw_fd()).ok_or(crate::errno::EBADF)
}

/// The ashmem region `fd` is open on, its control pages mapped under the
/// slot borrow: a request on them needs the fd no more. None: not one, or
/// being closed.
pub(in crate::sys) fn ashmem(fd: i32) -> Option<std::io::Result<Arc<crate::sys::ashmem::Open>>> {
    let _borrow = try_borrow(fd)?;
    require_guest_visible(fd).ok()?;
    let Some(Kind::Ashmem(open)) = get(fd) else {
        return None;
    };
    Some(open.region(fd).map(|_| open.clone()))
}

/// Pin `fd` for one write: an AF_UNIX datagram socket's fd is borrowed too.
/// Darwin's send on one never waits, for a full receiver fails it with
/// ENOBUFS; the wait for room takes a [`pin_guest`] pin.
pub fn pin_guest_write(fd: i32) -> Result<Pinned, crate::errno::Errno> {
    if let Some(borrow) = try_borrow(fd) {
        require_guest_visible(fd)?;
        let kind = get(fd);
        if matches!(&kind, Some(Kind::Sock(socket)) if socket.unix_datagram()) {
            return Ok(Pinned {
                source: fd,
                descriptor: None,
                kind,
                socket_allowed: true,
                fuse: None,
                borrowed: Some(borrow),
                plain: None,
            });
        }
    }
    pin_guest_io(fd)
}

/// Pin `fd` for one non-blocking I/O call (read, write, seek, stat). A regular
/// file's fd is borrowed in place, without the duplicate and close a pin costs;
/// a closer waits for the borrow (regular file I/O always finishes). Other fds,
/// which can block indefinitely, get a duplicate.
pub fn pin_guest_io(fd: i32) -> Result<Pinned, crate::errno::Errno> {
    let Some(borrow) = try_borrow(fd) else {
        return pin_guest(fd);
    };
    require_guest_visible(fd)?;
    let kind = get(fd);
    let known = Plain::known(fd);
    if kind.is_none() && matches!(known, Some(Plain::Pipe(_))) {
        drop(borrow);
        return pin_guest(fd);
    }
    // A regular file description, or a plain fd found regular since it was
    // published, is no FUSE marker socket: only others are asked (a
    // getsockopt).
    let regular = matches!(kind, Some(Kind::Regular(_))) || known.is_some() && kind.is_none();
    if !matches!(kind, None | Some(Kind::Regular(_)))
        || crate::sys::fuse_client::get(fd).is_some()
        || !regular && crate::sys::fuse_device::is_typed(fd)
    {
        clear_plain(fd);
        drop(borrow);
        return pin_guest(fd);
    }
    // Regular descriptions are checked at open, import and exec restore.
    // The borrow prevents replacement until this operation returns.
    let plain = if kind.is_some() {
        clear_plain(fd);
        None
    } else if known.is_some() {
        known
    } else {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut stat) } < 0 {
            return Err(crate::errno::last());
        }
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            drop(borrow);
            return pin_guest(fd);
        }
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(crate::errno::last());
        }
        let found = Plain::Regular(flags & libc::O_ACCMODE);
        // Serialize cache publication with Linux owner installation.
        let table = TABLE.read();
        if table.contains_key(&fd) {
            drop(table);
            drop(borrow);
            return pin_guest(fd);
        }
        found.note(fd);
        Some(found)
    };
    Ok(Pinned {
        source: fd,
        descriptor: None,
        kind,
        socket_allowed: false,
        fuse: None,
        borrowed: Some(borrow),
        plain,
    })
}

/// Held by a closer of `fd` until the fd is gone: new borrows take the
/// duplicating path, and other threads' borrows have ended.
pub(super) struct Draining(Option<usize>);

impl Drop for Draining {
    fn drop(&mut self) {
        if let Some(at) = self.0 {
            BORROWS[at].fetch_sub(CLOSER, std::sync::atomic::Ordering::Release);
        }
    }
}

pub(super) fn drain_borrows(fd: i32) -> Draining {
    use std::sync::atomic::Ordering;
    let Some(at) = usize::try_from(fd).ok().filter(|at| *at < BORROWS.len()) else {
        return Draining(None);
    };
    BORROWS[at].fetch_add(CLOSER, Ordering::Acquire);
    let own =
        OWN_BORROWS.with(|own| own.borrow().iter().filter(|other| **other == fd).count() as u32);
    while BORROWS[at].load(Ordering::Acquire) % CLOSER > own {
        std::thread::yield_now();
    }
    Draining(Some(at))
}

pub(super) static TABLE: LazyLock<RwLock<HashMap<i32, Kind>>> = LazyLock::new(Default::default);
