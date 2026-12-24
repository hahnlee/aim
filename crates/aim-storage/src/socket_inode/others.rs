//! The state of sockets a process does not hold: its sockets' peers, and those
//! bound where it sends or connects to.
use super::{
    Table,
    sweep::{DGRAM, STREAM, entries, is_groups, list, stripe, unix_sockets},
};
use crate::{
    kernfs::InodeState,
    socket_state::{Slot, SocketState},
};
use std::{
    collections::HashSet,
    io,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::atomic::Ordering::{Relaxed, SeqCst},
};

/// Linux's, in [`crate::socket_state::SocketState`]'s `shutdown`.
const RCV_SHUTDOWN: u32 = 1;

/// The state of the socket at address `cookie`, if it is recorded.
pub fn find(dir: &Path, cookie: u64) -> io::Result<Option<Slot>> {
    let mut stripe = stripe(dir)?;
    // Darwin reuses the address of a closed socket, whose record can stay
    // until the next sweep.
    let mut newest = None;
    stripe.retain(|index, bytes| {
        if bytes[32..40] == cookie.to_le_bytes() && !is_groups(bytes) {
            newest = newest.max(Some((Table::written(bytes), index)));
        }
        true
    })?;
    newest
        .map(|(_, index)| Slot::of(stripe.0.pin(), index))
        .transpose()
}

/// The processes that hold the recorded sockets `wanted` accepts, given their
/// states and whether they are INET ones; None if they are too many to tell.
pub fn holders(
    dir: &Path,
    wanted: impl Fn(&SocketState, bool) -> bool,
) -> io::Result<Option<HashSet<i32>>> {
    let region = InodeState::open(dir)?;
    let entries = entries(&region, &mut stripe(dir)?)?;
    let mut holders = HashSet::new();
    for entry in entries.values() {
        let state = &region.sockets()[entry.index];
        if wanted(state, entry.inet) {
            let Some(held) = state.holders() else {
                return Ok(None);
            };
            holders.extend(held);
        }
    }
    Ok(Some(holders))
}

/// The bytes queued at the AF_UNIX datagram socket at address `cookie`, None
/// once it is closed.
pub fn queued(cookie: u64) -> io::Result<Option<u32>> {
    let mut queued = None;
    list(DGRAM, |address, listed, _| {
        if address == cookie {
            queued = Some(listed.queued);
        }
    })?;
    Ok(queued)
}

/// Whether an AF_UNIX listener bound to a file then named `name` has its queue
/// full.
pub fn full(name: &[u8]) -> io::Result<bool> {
    let mut full = false;
    list(STREAM, |_, listed, path| {
        full |= listed.full && path.rsplit(|&byte| byte == b'/').next() == Some(name);
    })?;
    Ok(full)
}

/// Whether the AF_UNIX socket at address `from` is connected to the one at
/// `to`.
pub fn connected_to(from: u64, to: u64) -> io::Result<bool> {
    let (sockets, _) = unix_sockets()?;
    Ok(sockets
        .get(&to)
        .is_some_and(|to| sockets.get(&from).is_some_and(|from| from.peer == to.pcb)))
}

/// What tells the socket file at host `path` from any other.
pub fn file(path: &Path) -> Option<[u8; 16]> {
    let metadata = std::fs::metadata(path).ok()?;
    let mut file = [0; 16];
    file[..8].copy_from_slice(&metadata.dev().to_ne_bytes());
    file[8..].copy_from_slice(&metadata.ino().to_ne_bytes());
    Some(file)
}

impl Slot {
    /// After the shutdown of the socket, bound to a file, for receiving is
    /// recorded: those who send or connect to it are to look.
    pub fn refuse(&self) {
        self.region().socket_refusals().fetch_add(1, SeqCst);
    }

    /// Whether any socket refuses what is sent to its file: mostly none.
    pub fn refusals(&self) -> bool {
        self.region().socket_refusals().load(SeqCst) != 0
    }

    /// Whether the socket bound to `file` is shut for receiving.
    pub fn refused(&self, dir: &Path, file: &[u8; 16]) -> io::Result<bool> {
        let mut stripe = stripe(dir)?;
        let region: &InodeState = self.region();
        let refusals = region.socket_refusals();
        let seen = refusals.load(SeqCst);
        let (mut any, mut refused) = (false, false);
        stripe.retain(|index, bytes| {
            let state = &region.sockets()[index];
            if !is_groups(bytes)
                && state.shutdown.load(Relaxed) & RCV_SHUTDOWN != 0
                && let Some(bound) = state.file.get()
            {
                any = true;
                refused |= bound == file;
            }
            true
        })?;
        if !any {
            // Unless one refuses since. Only the lock's holder clears it.
            let _ = refusals.compare_exchange(seen, 0, SeqCst, SeqCst);
        }
        Ok(refused)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Receipt, Record};
    use super::*;
    use std::os::{fd::AsRawFd, unix::net::UnixDatagram};

    #[test]
    fn a_shut_socket_is_found_by_its_address_and_its_file() {
        let dir = std::env::temp_dir().join(format!("aim-socket-others-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let (path, moved) = (dir.join("bound"), dir.join("moved"));
        let socket = UnixDatagram::bind(&path).unwrap();
        let receipt = Receipt::mint(socket.as_raw_fd()).unwrap();
        let record = Record {
            uid: 1,
            gid: 1,
            mode: 0o777,
        };
        let slot = Table::allocate(&dir, receipt, record, None, None).unwrap();
        let bound = file(&path).unwrap();
        slot.file.set(Some(&bound));
        assert!(!slot.refusals());
        slot.shutdown.store(RCV_SHUTDOWN, Relaxed);
        slot.refuse();
        std::fs::rename(&path, &moved).unwrap();
        assert_eq!(file(&moved), Some(bound));
        assert!(slot.refused(&dir, &bound).unwrap());
        assert!(!slot.refused(&dir, &[0; 16]).unwrap());
        assert!(slot.refusals());

        let mut newer = Receipt::mint(socket.as_raw_fd()).unwrap();
        newer.generation[0] ^= 1;
        let newer = Table::allocate(&dir, newer, record, None, None).unwrap();
        let found = find(&dir, receipt.identity.cookie).unwrap().unwrap();
        assert_eq!(found.index(), newer.index());
        assert!(find(&dir, 1).unwrap().is_none());
        let own = HashSet::from([std::process::id() as i32]);
        assert_eq!(holders(&dir, |_, inet| !inet).unwrap(), Some(own));
        assert_eq!(holders(&dir, |_, inet| inet).unwrap(), Some(HashSet::new()));
        assert_eq!(queued(receipt.identity.cookie).unwrap(), Some(0));
        UnixDatagram::unbound()
            .unwrap()
            .send_to(b"abc", &moved)
            .unwrap();
        assert!(queued(receipt.identity.cookie).unwrap() > Some(2));

        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(!full(b"bound").unwrap());
        // SAFETY: of the listener's descriptor.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 1) }, 0);
        let _queued = std::os::unix::net::UnixStream::connect(&path).unwrap();
        assert!(full(b"bound").unwrap());

        // Once none refuses, none is looked for.
        Table::lock(&dir, receipt).unwrap().remove().unwrap();
        assert!(!newer.refused(&dir, &bound).unwrap());
        assert!(!newer.refusals());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
