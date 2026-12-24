//! Removes the records of sockets no process holds any more. Closing a
//! socket's last descriptor removes its record, but a process can also exit
//! or be killed with the socket open.
use super::{BLOCK, LIMIT, Table};
use crate::{
    kernfs::InodeState,
    shared_table::{Kind, MemoryStripe, Records},
    socket_state::Slot,
};
use std::{
    collections::{HashMap, HashSet},
    ffi::CStr,
    io,
    path::Path,
    sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
};

/// The last sweep's, in the shared table.
#[repr(C)]
pub(crate) struct Sweep {
    /// The count of records to sweep at.
    limit: AtomicU32,
    /// A time, and Darwin's count of the AF_UNIX sockets made until then or
    /// a little later.
    time: AtomicU64,
    generation: AtomicU64,
}

/// Records below which none are swept.
const FEW: usize = 512;

/// Whether the records reached the count to sweep at, which moves so that
/// one caller sweeps.
pub(super) fn due(slot: &Slot) -> bool {
    let at = &slot.region().socket_sweep().limit;
    let limit = at.load(Relaxed);
    slot.index() >= (limit as usize).max(FEW)
        && at
            .compare_exchange(limit, next(slot.index()), Relaxed, Relaxed)
            .is_ok()
}

/// Sweeps cost what the records since the last one do.
fn next(records: usize) -> u32 {
    (2 * records).clamp(FEW, LIMIT - 1) as u32
}

struct Entry {
    index: usize,
    cookie: u64,
    written: u64,
    /// AF_INET or AF_INET6: only such a socket has cgroup records.
    inet: bool,
    suspect: bool,
}

/// Darwin lists every AF_UNIX socket, one in a message included. It lists
/// other processes' INET sockets to entitled processes only, and none whose
/// connection was reset, so those are looked for among the processes'
/// descriptors. One on its way between two of them could be missed: it is
/// dead if it is still missing at the next sweep and nobody received it.
pub(super) fn sweep(dir: &Path) -> io::Result<()> {
    let region = InodeState::open(dir)?;
    let last = region.socket_sweep();
    let (entries, time, generation) = {
        let mut stripe = stripe(dir)?;
        (
            entries(&region, &mut stripe)?,
            last.time.load(Relaxed),
            last.generation.load(Relaxed),
        )
    };
    let mut newest = HashMap::new();
    for entry in entries.values() {
        let written = newest.entry(entry.cookie).or_insert(entry.written);
        *written = entry.written.max(*written);
    }
    let start = super::now();
    let (unix, made) = unix_sockets()?;
    // Darwin reuses a closed socket's address. The one that has it now is not
    // the recorded one if there is a newer record of it, or if it was made
    // after the last sweep and the record before.
    let current = |entry: &Entry| newest[&entry.cookie] == entry.written;
    let listed = |entry: &Entry| {
        unix.get(&entry.cookie)
            .is_some_and(|at| entry.written > time || at.generation <= generation)
    };
    let mut dead: HashSet<[u8; 40]> = HashSet::new();
    let mut unlisted = Vec::new();
    for (&key, entry) in &entries {
        if !current(entry) || !entry.inet && !listed(entry) {
            dead.insert(key);
        } else if entry.inet {
            unlisted.push((key, entry));
        }
    }
    let held = if unlisted.is_empty() {
        HashSet::new()
    } else {
        let mut held = HashSet::new();
        held_sockets(|_, cookie| {
            held.insert(cookie);
        })?;
        held
    };
    let mut stripe = stripe(dir)?;
    let mut suspects = HashMap::new();
    for (key, entry) in unlisted {
        let suspect = !held.contains(&entry.cookie);
        // Receiving it cleared the mark.
        if suspect && entry.suspect && region.sockets()[entry.index].suspect.load(Relaxed) {
            dead.insert(key);
        } else {
            suspects.insert(key, suspect);
        }
    }
    let mut kept = 0;
    stripe.retain(|index, bytes| {
        let key = key(bytes);
        if dead.contains(&key) {
            return false;
        }
        if let Some(&suspect) = suspects.get(&key)
            && !is_groups(bytes)
        {
            region.sockets()[index].suspect.store(suspect, Relaxed);
        }
        kept += 1;
        true
    })?;
    last.limit.store(next(kept), Relaxed);
    // In this order: the count holds for the earlier time too.
    last.generation.store(made, Relaxed);
    last.time.store(start, Relaxed);
    Ok(())
}

pub(super) fn stripe(dir: &Path) -> io::Result<MemoryStripe<BLOCK>> {
    Records::open(dir, Kind::Sockets, true).map(MemoryStripe)
}

fn key(bytes: &[u8; BLOCK]) -> [u8; 40] {
    bytes[8..48].try_into().unwrap()
}

pub(super) fn is_groups(bytes: &[u8; BLOCK]) -> bool {
    &bytes[..8] == b"SOCKCG01"
}

fn entries(
    region: &InodeState,
    stripe: &mut MemoryStripe<BLOCK>,
) -> io::Result<HashMap<[u8; 40], Entry>> {
    let mut entries = HashMap::new();
    let mut inet = HashSet::new();
    stripe.retain(|index, bytes| {
        let key = key(bytes);
        if is_groups(bytes) {
            inet.insert(key);
        } else {
            let entry = Entry {
                index,
                cookie: u64::from_le_bytes(key[24..32].try_into().unwrap()),
                written: Table::written(bytes),
                inet: false,
                suspect: region.sockets()[index].suspect.load(Relaxed),
            };
            entries.insert(key, entry);
        }
        true
    })?;
    for key in inet {
        if let Some(entry) = entries.get_mut(&key) {
            entry.inet = true;
        }
    }
    Ok(entries)
}

fn word(bytes: &[u8], at: usize) -> io::Result<u64> {
    let bytes = bytes.get(at..at + 8).ok_or_else(malformed)?;
    Ok(u64::from_ne_bytes(bytes.try_into().unwrap()))
}

fn malformed() -> io::Error {
    io::Error::from_raw_os_error(libc::EIO)
}

/// What Darwin lists of an AF_UNIX socket.
pub(super) struct Listed {
    /// The count of those made up to it.
    generation: u64,
    /// Its protocol control block, and the one it is connected to or 0.
    pub(super) pcb: u64,
    pub(super) peer: u64,
}

/// The system's AF_UNIX sockets by address, and the count of those made.
pub(super) fn unix_sockets() -> io::Result<(HashMap<u64, Listed>, u64)> {
    /// sizeof(struct xunpgen), around the list, and offsetof(.xug_gen).
    const XUNPGEN: usize = 24;
    const XUG_GEN: usize = 8;
    /// offsetof(struct xunpcb64, xu_unpp), (.xunp_socket), (.xunp_conn) and
    /// (.xunp_gencnt).
    const PCB: usize = 4;
    const SOCKET: usize = 28;
    const PEER: usize = 52;
    const GENCNT: usize = 92;
    let mut sockets = HashMap::new();
    let mut made = 0;
    for name in [c"net.local.stream.pcblist64", c"net.local.dgram.pcblist64"] {
        let list = sysctl(name)?;
        made = word(&list, XUG_GEN)?;
        let mut at = XUNPGEN;
        loop {
            let len = word(&list, at)? as u32 as usize;
            if len == XUNPGEN {
                break;
            }
            if len < GENCNT + 8 {
                return Err(malformed());
            }
            let listed = Listed {
                generation: word(&list, at + GENCNT)?,
                pcb: word(&list, at + PCB)?,
                peer: word(&list, at + PEER)?,
            };
            sockets.insert(word(&list, at + SOCKET)?, listed);
            at += len;
        }
    }
    Ok((sockets, made))
}

fn sysctl(name: &CStr) -> io::Result<Vec<u8>> {
    let read = |buffer: *mut libc::c_void, len: &mut usize| {
        // SAFETY: at most `len` bytes are written to `buffer`.
        match unsafe { libc::sysctlbyname(name.as_ptr(), buffer, len, std::ptr::null_mut(), 0) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    };
    loop {
        let mut len = 0;
        read(std::ptr::null_mut(), &mut len)?;
        // The list can grow meanwhile.
        len += len / 4 + 4096;
        let mut buffer = vec![0u8; len];
        match read(buffer.as_mut_ptr().cast(), &mut len) {
            Ok(()) => {
                buffer.truncate(len);
                return Ok(buffer);
            }
            Err(error) if error.raw_os_error() == Some(libc::ENOMEM) => {}
            Err(error) => return Err(error),
        }
    }
}

/// Calls `held` with each process of this user and the address of each socket
/// it holds as a descriptor or, in a Binder transaction, as a fileport.
pub(super) fn held_sockets(mut held: impl FnMut(i32, u64)) -> io::Result<()> {
    const PROC_UID_ONLY: u32 = 4;
    const PROC_PIDLISTFILEPORTS: i32 = 14;
    const PROC_PIDFDSOCKETINFO: i32 = 3;
    const PROC_PIDFILEPORTSOCKETINFO: i32 = 3;
    unsafe extern "C" {
        fn proc_pidfileportinfo(
            pid: i32,
            fileport: u32,
            flavor: i32,
            buffer: *mut libc::c_void,
            size: i32,
        ) -> i32;
    }
    let pids: Vec<i32> = listed(|buffer, size| unsafe {
        libc::proc_listpids(PROC_UID_ONLY, libc::geteuid(), buffer, size)
    })?;
    for pid in pids.into_iter().filter(|&pid| pid != 0) {
        // (descriptor or fileport, type) both ways.
        let list = |flavor| {
            listed::<[u32; 2]>(|buffer, size| unsafe {
                libc::proc_pidinfo(pid, flavor, 0, buffer, size)
            })
        };
        let fds = list(libc::PROC_PIDLISTFDS)?;
        let ports = list(PROC_PIDLISTFILEPORTS)?;
        let files = fds.into_iter().map(|file| (file, false));
        for ([file, ty], port) in files.chain(ports.into_iter().map(|file| (file, true))) {
            if ty != libc::PROX_FDTYPE_SOCKET as u32 {
                continue;
            }
            let mut info = [0u8; super::INFO];
            let (buffer, size) = (info.as_mut_ptr().cast(), info.len() as i32);
            // SAFETY: at most `size` bytes are written to `info`.
            let read = unsafe {
                if port {
                    proc_pidfileportinfo(pid, file, PROC_PIDFILEPORTSOCKETINFO, buffer, size)
                } else {
                    libc::proc_pidfdinfo(pid, file as i32, PROC_PIDFDSOCKETINFO, buffer, size)
                }
            };
            // Closed since, unless it was read.
            if read == size {
                held(pid, super::cookie(&info));
            }
        }
    }
    Ok(())
}

/// What `list` writes to a buffer of the given size, in bytes; nothing for a
/// process that exited.
fn listed<T: Copy + Default>(list: impl Fn(*mut libc::c_void, i32) -> i32) -> io::Result<Vec<T>> {
    let mut items = vec![T::default(); 1024];
    loop {
        let size = std::mem::size_of_val(&items[..]);
        // SAFETY: errno is this thread's.
        unsafe { *libc::__error() = 0 };
        let n = list(items.as_mut_ptr().cast(), size as i32);
        if n <= 0 {
            return match io::Error::last_os_error() {
                error if matches!(error.raw_os_error(), Some(0 | libc::ESRCH)) => Ok(Vec::new()),
                error => Err(error),
            };
        }
        if n as usize == size {
            items.resize(2 * items.len(), T::default());
            continue;
        }
        items.truncate(n as usize / size_of::<T>());
        return Ok(items);
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Receipt, Record, allocated};
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    };

    const RECORD: Record = Record {
        uid: 1,
        gid: 1,
        mode: 0o777,
    };

    fn directory(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("aim-sweep-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    fn inet(dir: &Path, fd: i32) -> Receipt {
        let receipt = Receipt::mint(fd).unwrap();
        Table::allocate(dir, receipt, RECORD, Some("group"), None).unwrap();
        receipt
    }

    fn recorded(dir: &Path, receipt: Receipt) -> bool {
        let mut table = Table::lock(dir, receipt).unwrap();
        table.read().unwrap().is_some()
    }

    #[test]
    fn a_sweep_removes_what_no_process_holds() {
        let dir = directory("held");
        let (open, closed) = UnixStream::pair().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let connect = || TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (reset, gone) = (connect(), connect());
        let peer = listener.accept().unwrap().0;
        let abort = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: an option of this test's socket.
        let set = unsafe {
            libc::setsockopt(
                peer.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&raw const abort).cast(),
                size_of::<libc::linger>() as u32,
            )
        };
        assert_eq!(set, 0);
        drop(peer);
        let unix = |fd: i32| allocated(&dir, fd, 1, 1).unwrap();
        // An earlier socket had this one's address.
        let earlier = unix(open.as_raw_fd());
        let live = [
            unix(open.as_raw_fd()),
            inet(&dir, reset.as_raw_fd()),
            inet(&dir, listener.as_raw_fd()),
        ];
        let dead = [unix(closed.as_raw_fd()), inet(&dir, gone.as_raw_fd())];
        drop((closed, gone));
        sweep(&dir).unwrap();
        assert!(!recorded(&dir, earlier) && !recorded(&dir, dead[0]));
        assert!(
            recorded(&dir, dead[1]),
            "an INET socket may be in a message"
        );
        // Received after all.
        let state = |receipt| {
            Table::lock(&dir, receipt)
                .unwrap()
                .state(&Default::default())
        };
        state(dead[1]).unwrap();
        sweep(&dir).unwrap();
        assert!(recorded(&dir, dead[1]));
        sweep(&dir).unwrap();
        assert!(!recorded(&dir, dead[1]));
        let mut table = Table::lock(&dir, dead[1]).unwrap();
        assert_eq!(table.groups().unwrap_err().kind(), io::ErrorKind::NotFound);
        drop(table);
        assert!(live.iter().all(|&receipt| recorded(&dir, receipt)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_record_does_not_live_on_in_a_later_socket_at_its_address() {
        let dir = directory("address");
        sweep(&dir).unwrap();
        let (socket, _peer) = UnixStream::pair().unwrap();
        let live = allocated(&dir, socket.as_raw_fd(), 1, 1).unwrap();
        sweep(&dir).unwrap();
        assert!(recorded(&dir, live));
        // As if it was written before the sweep, and its socket made after.
        let region = InodeState::open(&dir).unwrap();
        let last = region.socket_sweep();
        last.generation.store(
            unix_sockets().unwrap().0[&live.identity.cookie].generation - 1,
            Relaxed,
        );
        sweep(&dir).unwrap();
        assert!(!recorded(&dir, live));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_socket_in_a_message_keeps_its_record() {
        let dir = directory("message");
        // SAFETY: a new descriptor.
        let sent =
            unsafe { OwnedFd::from_raw_fd(libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM, 0)) };
        let receipt = allocated(&dir, sent.as_raw_fd(), 1, 1).unwrap();
        let (sender, receiver) = UnixStream::pair().unwrap();
        crate::socket_queue_root::tests::send(&sender, sent.as_fd());
        drop(sent);
        sweep(&dir).unwrap();
        assert!(recorded(&dir, receipt));
        drop((sender, receiver));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn records_left_behind_do_not_pile_up() {
        let dir = directory("pile");
        let highest = (0..4 * FEW)
            .map(|_| {
                let (socket, _) = UnixStream::pair().unwrap();
                let receipt = Receipt::mint(socket.as_raw_fd()).unwrap();
                let slot = Table::allocate(&dir, receipt, RECORD, None, None).unwrap();
                slot.index()
            })
            .max();
        // The one that swept still holds its own.
        assert_eq!(highest, Some(FEW + 1));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
